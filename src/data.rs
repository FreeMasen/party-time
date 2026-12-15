//! Database schema and queries. Every function here takes a plain
//! `&mut Connection` so it can run inside the pool's `interact` closure.

use duckdb::{Connection, OptionalExt, Row, params, types::Type};
use jiff::{Timestamp, civil::DateTime, tz::TimeZone};
use serde::{Deserialize, Serialize};

/// Idempotent schema setup, run at server start.
///
/// There are deliberately no FOREIGN KEY constraints: DuckDB implements an
/// UPDATE of an indexed column (e.g. rotating `guests.token`) as delete +
/// insert, which a referencing foreign key would reject. Referential checks
/// live in the queries below instead.
pub const SCHEMA: &str = "
CREATE SEQUENCE IF NOT EXISTS events_id_seq;
CREATE TABLE IF NOT EXISTS events (
    id          BIGINT PRIMARY KEY DEFAULT nextval('events_id_seq'),
    title       VARCHAR NOT NULL,
    starts_at   TIMESTAMP NOT NULL,
    location    VARCHAR NOT NULL DEFAULT '',
    description VARCHAR NOT NULL DEFAULT ''
);

CREATE SEQUENCE IF NOT EXISTS guests_id_seq;
CREATE TABLE IF NOT EXISTS guests (
    id    BIGINT PRIMARY KEY DEFAULT nextval('guests_id_seq'),
    name  VARCHAR NOT NULL,
    email VARCHAR UNIQUE,
    token VARCHAR NOT NULL UNIQUE
);

ALTER TABLE events ADD COLUMN IF NOT EXISTS ends_at TIMESTAMP;

CREATE TABLE IF NOT EXISTS invitations (
    event_id     BIGINT NOT NULL,
    guest_id     BIGINT NOT NULL,
    response     VARCHAR CHECK (response IN ('yes', 'no', 'maybe')),
    responded_at TIMESTAMPTZ,
    PRIMARY KEY (event_id, guest_id)
);

-- `created_at` is UTC. Private comments are visible only to their author
-- and the host.
CREATE SEQUENCE IF NOT EXISTS comments_id_seq;
CREATE TABLE IF NOT EXISTS comments (
    id         BIGINT PRIMARY KEY DEFAULT nextval('comments_id_seq'),
    event_id   BIGINT NOT NULL,
    guest_id   BIGINT NOT NULL,
    created_at TIMESTAMP NOT NULL,
    content    VARCHAR NOT NULL,
    private    BOOLEAN NOT NULL DEFAULT false
);
CREATE INDEX IF NOT EXISTS comments_event_idx ON comments (event_id);
";

pub fn init(c: &mut Connection) -> anyhow::Result<()> {
    c.execute_batch(SCHEMA)?;
    migrate_notes_to_comments(c)?;
    Ok(())
}

/// Databases from before comments existed have `invitations.note`, which
/// was a note to the host. Each non-empty one becomes a private comment from
/// that guest, then the column is dropped.
fn migrate_notes_to_comments(c: &mut Connection) -> anyhow::Result<()> {
    let has_note: bool = c.query_row(
        "SELECT count(*) > 0 FROM duckdb_columns() \
         WHERE table_name = 'invitations' AND column_name = 'note'",
        [],
        |r| r.get(0),
    )?;
    if !has_note {
        return Ok(());
    }
    let t = c.transaction()?;
    // epoch_us / make_timestamp turn the TIMESTAMPTZ into a UTC TIMESTAMP
    // without depending on the session's time zone.
    let moved = t.execute(
        "INSERT INTO comments (event_id, guest_id, created_at, content, private) \
         SELECT event_id, guest_id, \
                coalesce(make_timestamp(epoch_us(responded_at)), CAST(? AS TIMESTAMP)), \
                note, true \
         FROM invitations WHERE trim(note) <> ''",
        [utc_civil(Timestamp::now()).to_string()],
    )?;
    t.execute_batch("ALTER TABLE invitations DROP COLUMN note")?;
    t.commit()?;
    tracing::info!("moved {moved} RSVP notes into private comments");
    Ok(())
}

fn utc_civil(ts: Timestamp) -> DateTime {
    ts.to_zoned_datetime(TimeZone::UTC).datetime()
}

/// A fresh 256-bit random token, hex encoded. This is the guest's whole
/// credential, so it must come from the OS CSPRNG.
pub fn new_token() -> String {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).expect("OS random number generator unavailable");
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Event times are wall-clock times with no zone, in the server's
/// configured time zone (see `AppState::tz`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Event {
    pub id: i64,
    pub title: String,
    pub starts_at: DateTime,
    pub ends_at: Option<DateTime>,
    pub location: String,
    pub description: String,
}

impl Event {
    /// When the event is over. Events without an end time are treated as
    /// over once they start.
    pub fn over_at(&self) -> DateTime {
        self.ends_at.unwrap_or(self.starts_at)
    }
}

/// The SQL equivalent of `Event::over_at`.
const OVER_AT: &str = "coalesce(e.ends_at, e.starts_at)";

/// DuckDB TIMESTAMP <-> jiff goes through ISO 8601 text, which both sides
/// parse and print without loss at second precision.
const SQL_ISO: &str = "'%Y-%m-%dT%H:%M:%S'";

fn event_cols() -> String {
    format!(
        "e.id, e.title, strftime(e.starts_at, {SQL_ISO}), strftime(e.ends_at, {SQL_ISO}), \
         e.location, e.description"
    )
}

fn parse_datetime(r: &Row<'_>, idx: usize) -> duckdb::Result<Option<DateTime>> {
    let Some(text) = r.get::<_, Option<String>>(idx)? else {
        return Ok(None);
    };
    text.parse()
        .map(Some)
        .map_err(|e| duckdb::Error::FromSqlConversionFailure(idx, Type::Text, Box::new(e)))
}

fn event_from_row(r: &Row<'_>) -> duckdb::Result<Event> {
    Ok(Event {
        id: r.get(0)?,
        title: r.get(1)?,
        starts_at: parse_datetime(r, 2)?.ok_or(duckdb::Error::InvalidColumnType(
            2,
            "starts_at".into(),
            Type::Null,
        ))?,
        ends_at: parse_datetime(r, 3)?,
        location: r.get(4)?,
        description: r.get(5)?,
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Guest {
    pub id: i64,
    pub name: String,
    pub email: Option<String>,
    #[serde(skip_serializing)]
    pub token: String,
}

const GUEST_COLS: &str = "id, name, email, token";

fn guest_from_row(r: &Row<'_>) -> duckdb::Result<Guest> {
    Ok(Guest {
        id: r.get(0)?,
        name: r.get(1)?,
        email: r.get(2)?,
        token: r.get(3)?,
    })
}

/// One of a guest's invitations, with their current answer.
#[derive(Debug, Clone, Serialize)]
pub struct GuestInvite {
    pub event: Event,
    pub response: Option<String>,
    pub counts: RsvpCounts,
}

/// How many invitees have answered each way.
#[derive(Debug, Clone, Copy, Default, Serialize)]
pub struct RsvpCounts {
    pub yes: i64,
    pub no: i64,
    pub maybe: i64,
}

/// One guest's answer for an event, for the host.
#[derive(Debug, Clone)]
pub struct Rsvp {
    pub guest: Guest,
    pub response: Option<String>,
}

pub const RESPONSES: [&str; 3] = ["yes", "no", "maybe"];

pub fn create_event(
    c: &mut Connection,
    title: &str,
    starts_at: DateTime,
    ends_at: Option<DateTime>,
    location: &str,
    description: &str,
) -> anyhow::Result<Event> {
    let id: i64 = c.query_row(
        "INSERT INTO events (title, starts_at, ends_at, location, description) \
         VALUES (?, CAST(? AS TIMESTAMP), CAST(? AS TIMESTAMP), ?, ?) RETURNING id",
        params![
            title,
            starts_at.to_string(),
            ends_at.map(|e| e.to_string()),
            location,
            description
        ],
        |r| r.get(0),
    )?;
    get_event(c, id)?.ok_or_else(|| anyhow::anyhow!("event {id} vanished right after insert"))
}

pub fn get_event(c: &mut Connection, id: i64) -> anyhow::Result<Option<Event>> {
    Ok(c
        .query_row(
            &format!("SELECT {} FROM events e WHERE e.id = ?", event_cols()),
            [id],
            event_from_row,
        )
        .optional()?)
}

pub fn list_events(c: &mut Connection) -> anyhow::Result<Vec<Event>> {
    let mut stmt = c.prepare(&format!(
        "SELECT {} FROM events e ORDER BY e.starts_at",
        event_cols()
    ))?;
    let rows = stmt.query_map([], event_from_row)?;
    Ok(rows.collect::<Result<_, _>>()?)
}

pub enum CreateGuest {
    Created(Guest),
    /// Emails are unique; this is the guest who already has it.
    EmailTaken(Guest),
}

pub fn create_guest(
    c: &mut Connection,
    name: &str,
    email: Option<&str>,
) -> anyhow::Result<CreateGuest> {
    let t = c.transaction()?;
    if let Some(email) = email {
        let existing = t
            .query_row(
                &format!("SELECT {GUEST_COLS} FROM guests WHERE email = ?"),
                [email],
                guest_from_row,
            )
            .optional()?;
        if let Some(existing) = existing {
            return Ok(CreateGuest::EmailTaken(existing));
        }
    }
    let guest = t.query_row(
        &format!("INSERT INTO guests (name, email, token) VALUES (?, ?, ?) RETURNING {GUEST_COLS}"),
        params![name, email, new_token()],
        guest_from_row,
    )?;
    t.commit()?;
    Ok(CreateGuest::Created(guest))
}

pub fn get_guest(c: &Connection, id: i64) -> anyhow::Result<Option<Guest>> {
    Ok(c
        .query_row(
            &format!("SELECT {GUEST_COLS} FROM guests WHERE id = ?"),
            [id],
            guest_from_row,
        )
        .optional()?)
}

/// Every guest, with how many events they're invited to.
pub fn list_guests(c: &mut Connection) -> anyhow::Result<Vec<(Guest, i64)>> {
    let mut stmt = c.prepare(
        "SELECT g.id, g.name, g.email, g.token, count(i.event_id) \
         FROM guests g LEFT JOIN invitations i ON i.guest_id = g.id \
         GROUP BY ALL ORDER BY g.name, g.id",
    )?;
    let rows = stmt.query_map([], |r| Ok((guest_from_row(r)?, r.get(4)?)))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

pub enum InviteOutcome {
    Invited(Guest),
    AlreadyInvited(Guest),
    NoSuchEvent,
    NoSuchGuest,
}

/// Invites an existing guest to an event. Their link stays the same, so it
/// shows every event they're invited to.
pub fn invite(c: &mut Connection, event_id: i64, guest_id: i64) -> anyhow::Result<InviteOutcome> {
    let t = c.transaction()?;
    let event_exists: bool = t.query_row(
        "SELECT count(*) > 0 FROM events WHERE id = ?",
        [event_id],
        |r| r.get(0),
    )?;
    if !event_exists {
        return Ok(InviteOutcome::NoSuchEvent);
    }
    let Some(guest) = get_guest(&t, guest_id)? else {
        return Ok(InviteOutcome::NoSuchGuest);
    };
    let inserted = t.execute(
        "INSERT OR IGNORE INTO invitations (event_id, guest_id) VALUES (?, ?)",
        params![event_id, guest_id],
    )?;
    t.commit()?;
    Ok(if inserted == 1 {
        InviteOutcome::Invited(guest)
    } else {
        InviteOutcome::AlreadyInvited(guest)
    })
}

pub fn guest_by_token(c: &mut Connection, token: &str) -> anyhow::Result<Option<Guest>> {
    Ok(c
        .query_row(
            &format!("SELECT {GUEST_COLS} FROM guests WHERE token = ?"),
            [token],
            guest_from_row,
        )
        .optional()?)
}

fn guest_invite_from_row(r: &Row<'_>) -> duckdb::Result<GuestInvite> {
    Ok(GuestInvite {
        event: event_from_row(r)?,
        response: r.get(6)?,
        counts: RsvpCounts {
            yes: r.get(7)?,
            no: r.get(8)?,
            maybe: r.get(9)?,
        },
    })
}

/// Columns for `guest_invite_from_row`: the event, the guest's own answer,
/// then everyone's yes/no/maybe counts. Expects `events e` and
/// `invitations i` in the FROM clause.
fn guest_invite_cols() -> String {
    let count = |answer: &str| {
        format!(
            "(SELECT count(*) FROM invitations x \
              WHERE x.event_id = e.id AND x.response = '{answer}')"
        )
    };
    format!(
        "{}, i.response, {}, {}, {}",
        event_cols(),
        count("yes"),
        count("no"),
        count("maybe")
    )
}

/// One of the guest's invitations, or `None` if they aren't invited.
pub fn guest_invitation(
    c: &mut Connection,
    guest_id: i64,
    event_id: i64,
) -> anyhow::Result<Option<GuestInvite>> {
    Ok(c
        .query_row(
            &format!(
                "SELECT {} FROM invitations i JOIN events e ON e.id = i.event_id \
                 WHERE i.guest_id = ? AND i.event_id = ?",
                guest_invite_cols()
            ),
            [guest_id, event_id],
            guest_invite_from_row,
        )
        .optional()?)
}

/// The guest's invitations to events that are still upcoming, or were over
/// at or after `over_since`, soonest first.
pub fn recent_invitations(
    c: &mut Connection,
    guest_id: i64,
    over_since: DateTime,
) -> anyhow::Result<Vec<GuestInvite>> {
    let mut stmt = c.prepare(&format!(
        "SELECT {} FROM invitations i JOIN events e ON e.id = i.event_id \
         WHERE i.guest_id = ? AND {OVER_AT} >= CAST(? AS TIMESTAMP) \
         ORDER BY e.starts_at, e.id",
        guest_invite_cols()
    ))?;
    let rows = stmt.query_map(params![guest_id, over_since.to_string()], guest_invite_from_row)?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// One page of the guest's invitations to events that were over before
/// `over_before`, most recent first.
pub struct PastPage {
    pub invites: Vec<GuestInvite>,
    pub has_more: bool,
}

pub fn past_invitations(
    c: &mut Connection,
    guest_id: i64,
    over_before: DateTime,
    offset: u32,
    limit: u32,
) -> anyhow::Result<PastPage> {
    let mut stmt = c.prepare(&format!(
        "SELECT {} FROM invitations i JOIN events e ON e.id = i.event_id \
         WHERE i.guest_id = ? AND {OVER_AT} < CAST(? AS TIMESTAMP) \
         ORDER BY {OVER_AT} DESC, e.id DESC \
         LIMIT ? OFFSET ?",
        guest_invite_cols()
    ))?;
    // Ask for one extra row to learn whether another page exists.
    let rows = stmt.query_map(
        params![guest_id, over_before.to_string(), limit + 1, offset],
        guest_invite_from_row,
    )?;
    let mut invites: Vec<GuestInvite> = rows.collect::<Result<_, _>>()?;
    let has_more = invites.len() > limit as usize;
    invites.truncate(limit as usize);
    Ok(PastPage { invites, has_more })
}

pub enum RsvpOutcome {
    Saved,
    NotInvited,
    EventOver,
}

/// Records a guest's answer, unless the event is already over at `now`.
pub fn set_rsvp(
    c: &mut Connection,
    event_id: i64,
    guest_id: i64,
    response: &str,
    now: DateTime,
) -> anyhow::Result<RsvpOutcome> {
    let t = c.transaction()?;
    let over: Option<bool> = t
        .query_row(
            &format!(
                "SELECT {OVER_AT} <= CAST(? AS TIMESTAMP) \
                 FROM invitations i JOIN events e ON e.id = i.event_id \
                 WHERE i.event_id = ? AND i.guest_id = ?"
            ),
            params![now.to_string(), event_id, guest_id],
            |r| r.get(0),
        )
        .optional()?;
    let outcome = match over {
        None => RsvpOutcome::NotInvited,
        Some(true) => RsvpOutcome::EventOver,
        Some(false) => {
            t.execute(
                "UPDATE invitations SET response = ?, responded_at = current_timestamp \
                 WHERE event_id = ? AND guest_id = ?",
                params![response, event_id, guest_id],
            )?;
            RsvpOutcome::Saved
        }
    };
    t.commit()?;
    Ok(outcome)
}

pub fn rsvps_for_event(c: &mut Connection, event_id: i64) -> anyhow::Result<Vec<Rsvp>> {
    let mut stmt = c.prepare(
        "SELECT g.id, g.name, g.email, g.token, i.response \
         FROM invitations i JOIN guests g ON g.id = i.guest_id \
         WHERE i.event_id = ? ORDER BY g.name",
    )?;
    let rows = stmt.query_map([event_id], |r| {
        Ok(Rsvp {
            guest: guest_from_row(r)?,
            response: r.get(4)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Comment {
    pub id: i64,
    pub event_id: i64,
    /// The guest who wrote it.
    pub guest_id: i64,
    pub author: String,
    pub created_at: Timestamp,
    pub content: String,
    /// Visible only to the author and the host.
    pub private: bool,
}

fn comment_select() -> String {
    format!(
        "SELECT c.id, c.event_id, c.guest_id, g.name, strftime(c.created_at, {SQL_ISO}), \
                c.content, c.private \
         FROM comments c JOIN guests g ON g.id = c.guest_id"
    )
}

fn comment_from_row(r: &Row<'_>) -> duckdb::Result<Comment> {
    let created_utc = parse_datetime(r, 4)?
        .ok_or(duckdb::Error::InvalidColumnType(4, "created_at".into(), Type::Null))?;
    let created_at = created_utc
        .to_zoned_datetime(TimeZone::UTC)
        .map_err(|e| duckdb::Error::FromSqlConversionFailure(4, Type::Text, Box::new(e)))?
        .timestamp();
    Ok(Comment {
        id: r.get(0)?,
        event_id: r.get(1)?,
        guest_id: r.get(2)?,
        author: r.get(3)?,
        created_at,
        content: r.get(5)?,
        private: r.get(6)?,
    })
}

/// Adds a comment from an invited guest. Returns false if they aren't
/// invited to the event.
pub fn add_comment(
    c: &mut Connection,
    event_id: i64,
    guest_id: i64,
    content: &str,
    private: bool,
    now: Timestamp,
) -> anyhow::Result<bool> {
    let t = c.transaction()?;
    let invited: bool = t.query_row(
        "SELECT count(*) > 0 FROM invitations WHERE event_id = ? AND guest_id = ?",
        [event_id, guest_id],
        |r| r.get(0),
    )?;
    if !invited {
        return Ok(false);
    }
    t.execute(
        "INSERT INTO comments (event_id, guest_id, created_at, content, private) \
         VALUES (?, ?, CAST(? AS TIMESTAMP), ?, ?)",
        params![event_id, guest_id, utc_civil(now).to_string(), content, private],
    )?;
    t.commit()?;
    Ok(true)
}

/// Comments on `event_ids` that `guest_id` may see: every public comment
/// plus their own private ones, and only on events they're invited to.
/// Oldest first.
pub fn comments_visible_to(
    c: &mut Connection,
    guest_id: i64,
    event_ids: &[i64],
) -> anyhow::Result<Vec<Comment>> {
    if event_ids.is_empty() {
        return Ok(Vec::new());
    }
    let placeholders = vec!["?"; event_ids.len()].join(", ");
    let mut stmt = c.prepare(&format!(
        "{} WHERE c.event_id IN ({placeholders}) \
           AND c.event_id IN (SELECT event_id FROM invitations WHERE guest_id = ?) \
           AND (NOT c.private OR c.guest_id = ?) \
         ORDER BY c.created_at, c.id",
        comment_select()
    ))?;
    let args = event_ids.iter().copied().chain([guest_id, guest_id]);
    let rows = stmt.query_map(duckdb::params_from_iter(args), comment_from_row)?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Every comment on an event, private ones included. Host only.
pub fn comments_for_event(c: &mut Connection, event_id: i64) -> anyhow::Result<Vec<Comment>> {
    let mut stmt = c.prepare(&format!(
        "{} WHERE c.event_id = ? ORDER BY c.created_at, c.id",
        comment_select()
    ))?;
    let rows = stmt.query_map([event_id], comment_from_row)?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Gives a guest a new token, which kills their old link.
pub fn rotate_token(c: &mut Connection, guest_id: i64) -> anyhow::Result<Option<Guest>> {
    Ok(c
        .query_row(
            &format!("UPDATE guests SET token = ? WHERE id = ? RETURNING {GUEST_COLS}"),
            params![new_token(), guest_id],
            guest_from_row,
        )
        .optional()?)
}
