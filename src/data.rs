//! Database schema and queries. Every function here takes a plain
//! `&mut Connection` so it can run inside the pool's `interact` closure.

use duckdb::{Connection, OptionalExt, Row, params};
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

CREATE TABLE IF NOT EXISTS invitations (
    event_id     BIGINT NOT NULL,
    guest_id     BIGINT NOT NULL,
    response     VARCHAR CHECK (response IN ('yes', 'no', 'maybe')),
    note         VARCHAR NOT NULL DEFAULT '',
    responded_at TIMESTAMPTZ,
    PRIMARY KEY (event_id, guest_id)
);
";

pub fn init(c: &mut Connection) -> anyhow::Result<()> {
    c.execute_batch(SCHEMA)?;
    Ok(())
}

/// A fresh 256-bit random token, hex encoded. This is the guest's whole
/// credential, so it must come from the OS CSPRNG.
pub fn new_token() -> String {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).expect("OS random number generator unavailable");
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Event {
    pub id: i64,
    pub title: String,
    /// `YYYY-MM-DD HH:MM`, for the CLI.
    pub starts_at: String,
    /// Human-friendly, for guests: "Saturday, January 2, 2027 at 7:00 PM".
    pub when: String,
    pub location: String,
    pub description: String,
}

const EVENT_COLS: &str = "e.id, e.title, \
    strftime(e.starts_at, '%Y-%m-%d %H:%M'), \
    strftime(e.starts_at, '%A, %B %-d, %Y at %-I:%M %p'), \
    e.location, e.description";

fn event_from_row(r: &Row<'_>) -> duckdb::Result<Event> {
    Ok(Event {
        id: r.get(0)?,
        title: r.get(1)?,
        starts_at: r.get(2)?,
        when: r.get(3)?,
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
    pub note: String,
}

/// One guest's answer for an event, for the host.
#[derive(Debug, Clone)]
pub struct Rsvp {
    pub guest: Guest,
    pub response: Option<String>,
    pub note: String,
}

pub const RESPONSES: [&str; 3] = ["yes", "no", "maybe"];

/// Returns `None` when `starts_at` isn't a timestamp DuckDB can parse.
pub fn create_event(
    c: &mut Connection,
    title: &str,
    starts_at: &str,
    location: &str,
    description: &str,
) -> anyhow::Result<Option<Event>> {
    let valid: bool = c.query_row(
        "SELECT TRY_CAST(? AS TIMESTAMP) IS NOT NULL",
        [starts_at],
        |r| r.get(0),
    )?;
    if !valid {
        return Ok(None);
    }
    let id: i64 = c.query_row(
        "INSERT INTO events (title, starts_at, location, description) \
         VALUES (?, CAST(? AS TIMESTAMP), ?, ?) RETURNING id",
        params![title, starts_at, location, description],
        |r| r.get(0),
    )?;
    get_event(c, id)
}

pub fn get_event(c: &mut Connection, id: i64) -> anyhow::Result<Option<Event>> {
    Ok(c
        .query_row(
            &format!("SELECT {EVENT_COLS} FROM events e WHERE e.id = ?"),
            [id],
            event_from_row,
        )
        .optional()?)
}

pub fn list_events(c: &mut Connection) -> anyhow::Result<Vec<Event>> {
    let mut stmt = c.prepare(&format!(
        "SELECT {EVENT_COLS} FROM events e ORDER BY e.starts_at"
    ))?;
    let rows = stmt.query_map([], event_from_row)?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Invites a guest to an event, reusing the existing guest (and so their
/// link) when the email matches one already on file. Inviting someone twice
/// is a no-op. Returns `None` if the event doesn't exist.
pub fn invite(
    c: &mut Connection,
    event_id: i64,
    name: &str,
    email: Option<&str>,
) -> anyhow::Result<Option<Guest>> {
    let t = c.transaction()?;
    let event_exists: bool = t.query_row(
        "SELECT count(*) > 0 FROM events WHERE id = ?",
        [event_id],
        |r| r.get(0),
    )?;
    if !event_exists {
        return Ok(None);
    }
    let existing = match email {
        Some(email) => t
            .query_row(
                &format!("SELECT {GUEST_COLS} FROM guests WHERE email = ?"),
                [email],
                guest_from_row,
            )
            .optional()?,
        None => None,
    };
    let guest = match existing {
        Some(g) => g,
        None => t.query_row(
            &format!("INSERT INTO guests (name, email, token) VALUES (?, ?, ?) RETURNING {GUEST_COLS}"),
            params![name, email, new_token()],
            guest_from_row,
        )?,
    };
    t.execute(
        "INSERT OR IGNORE INTO invitations (event_id, guest_id) VALUES (?, ?)",
        params![event_id, guest.id],
    )?;
    t.commit()?;
    Ok(Some(guest))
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

pub fn invitations_for_guest(c: &mut Connection, guest_id: i64) -> anyhow::Result<Vec<GuestInvite>> {
    let mut stmt = c.prepare(&format!(
        "SELECT {EVENT_COLS}, i.response, i.note \
         FROM invitations i JOIN events e ON e.id = i.event_id \
         WHERE i.guest_id = ? ORDER BY e.starts_at"
    ))?;
    let rows = stmt.query_map([guest_id], |r| {
        Ok(GuestInvite {
            event: event_from_row(r)?,
            response: r.get(6)?,
            note: r.get(7)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Returns false if this guest isn't invited to this event.
pub fn set_rsvp(
    c: &mut Connection,
    event_id: i64,
    guest_id: i64,
    response: &str,
    note: &str,
) -> anyhow::Result<bool> {
    let changed = c.execute(
        "UPDATE invitations SET response = ?, note = ?, responded_at = current_timestamp \
         WHERE event_id = ? AND guest_id = ?",
        params![response, note, event_id, guest_id],
    )?;
    Ok(changed == 1)
}

pub fn rsvps_for_event(c: &mut Connection, event_id: i64) -> anyhow::Result<Vec<Rsvp>> {
    let mut stmt = c.prepare(
        "SELECT g.id, g.name, g.email, g.token, i.response, i.note \
         FROM invitations i JOIN guests g ON g.id = i.guest_id \
         WHERE i.event_id = ? ORDER BY g.name",
    )?;
    let rows = stmt.query_map([event_id], |r| {
        Ok(Rsvp {
            guest: guest_from_row(r)?,
            response: r.get(4)?,
            note: r.get(5)?,
        })
    })?;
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
