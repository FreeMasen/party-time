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

-- Key/value settings, e.g. `default_host_id`, written by `party-time init`.
CREATE TABLE IF NOT EXISTS settings (
    key   VARCHAR PRIMARY KEY,
    value VARCHAR NOT NULL
);

CREATE TABLE IF NOT EXISTS invitations (
    event_id     BIGINT NOT NULL,
    guest_id     BIGINT NOT NULL,
    response     VARCHAR CHECK (response IN ('yes', 'no', 'maybe')),
    responded_at TIMESTAMPTZ,
    PRIMARY KEY (event_id, guest_id)
);

-- Hosts are invitees with `host` set; an event can have several. Every
-- event needs at least one: `serve` won't start while any lack a host, and
-- `party-time init` assigns events from before hosts existed. NULL (from
-- rows that predate the column) means not a host.
ALTER TABLE invitations ADD COLUMN IF NOT EXISTS host BOOLEAN DEFAULT false;

-- `created_at` is UTC. Private comments are visible only to their author
-- and the event's hosts.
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

-- A second per-guest secret for their Atom feed URL. Feed readers can't
-- send cookies, and feed URLs get synced and shared, so this one only lets
-- you read the feed: it can't sign in, RSVP or comment. Backfilled for
-- older rows by `init`, then unique-indexed.
ALTER TABLE guests ADD COLUMN IF NOT EXISTS feed_token VARCHAR;

-- When the guest was invited (UTC), for the feed. Older rows are
-- backfilled with the time of the upgrade.
ALTER TABLE invitations ADD COLUMN IF NOT EXISTS invited_at TIMESTAMP;

-- When the event was cancelled (UTC); NULL while it's on.
ALTER TABLE events ADD COLUMN IF NOT EXISTS cancelled_at TIMESTAMP;

-- Every edit, cancellation and restore, for the banner on the event and
-- the guests' feeds. `before` is JSON holding the old values of the
-- fields that changed (see `ChangedFrom`); `changed_at` is UTC.
CREATE SEQUENCE IF NOT EXISTS event_changes_id_seq;
CREATE TABLE IF NOT EXISTS event_changes (
    id         BIGINT PRIMARY KEY DEFAULT nextval('event_changes_id_seq'),
    event_id   BIGINT NOT NULL,
    changed_at TIMESTAMP NOT NULL,
    kind       VARCHAR NOT NULL CHECK (kind IN ('edited', 'cancelled', 'restored')),
    before     VARCHAR NOT NULL DEFAULT '{}',
    note       VARCHAR NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS event_changes_event_idx ON event_changes (event_id);

-- Guests the admin lets plan their own parties on the site
-- (`party-time guest allow-events`).
ALTER TABLE guests ADD COLUMN IF NOT EXISTS can_create_events BOOLEAN DEFAULT false;

-- When a guest asked to host parties, until the admin answers
-- (`guest allow-events` or `guest deny-host`). Guests can only ask when
-- PARTY_HOST_REQUESTS is on.
ALTER TABLE guests ADD COLUMN IF NOT EXISTS host_requested_at TIMESTAMP;

-- Who made the event on the site; NULL when the admin made it with the CLI.
ALTER TABLE events ADD COLUMN IF NOT EXISTS created_by BIGINT;

-- The host who invited this guest from the event page; NULL for the admin.
ALTER TABLE invitations ADD COLUMN IF NOT EXISTS invited_by BIGINT;

-- Guests a host added on the site (NULL: added by the admin). A host saw
-- their first link, so it works once: opening it swaps in a fresh token
-- (`claimed_at`, UTC) that only the guest's browser has.
ALTER TABLE guests ADD COLUMN IF NOT EXISTS added_by BIGINT;
ALTER TABLE guests ADD COLUMN IF NOT EXISTS claimed_at TIMESTAMP;
-- When the guest last made themselves a new link (UTC), for the rate limit.
ALTER TABLE guests ADD COLUMN IF NOT EXISTS token_rotated_at TIMESTAMP;
-- The same for their feed/calendar address, which changes separately: a new
-- link shouldn't break their subscriptions.
ALTER TABLE guests ADD COLUMN IF NOT EXISTS feed_rotated_at TIMESTAMP;
-- The calendar's own read-only address (it shared the feed's until rc4).
ALTER TABLE guests ADD COLUMN IF NOT EXISTS calendar_token VARCHAR;
ALTER TABLE guests ADD COLUMN IF NOT EXISTS calendar_rotated_at TIMESTAMP;

-- Emailed sign-in links (only with outgoing email on): single use, valid for
-- `SIGN_IN_VALID`. A guest can have a few outstanding (each email they asked
-- for works); using one spends them all. Not the guest's private link;
-- opening one signs the browser in with that.
CREATE TABLE IF NOT EXISTS sign_in_links (
    token      VARCHAR PRIMARY KEY,
    guest_id   BIGINT NOT NULL,
    created_at TIMESTAMP NOT NULL
);
-- When the guest last asked for one (UTC), for the rate limit.
ALTER TABLE guests ADD COLUMN IF NOT EXISTS sign_in_requested_at TIMESTAMP;

-- How many people each guest may bring along (0: nobody). New events get
-- `DEFAULT_PLUS_ONES`; events from before plus-ones existed allow none.
ALTER TABLE events ADD COLUMN IF NOT EXISTS plus_one_limit INTEGER DEFAULT 0;
-- When the host would like answers by (wall-clock, like starts_at). Shown
-- on the party; RSVPs still work after it.
ALTER TABLE events ADD COLUMN IF NOT EXISTS rsvp_by TIMESTAMP;
-- Who a guest who said yes is bringing: how many, and optionally their names.
ALTER TABLE invitations ADD COLUMN IF NOT EXISTS plus_ones INTEGER DEFAULT 0;
ALTER TABLE invitations ADD COLUMN IF NOT EXISTS plus_one_names VARCHAR DEFAULT '';

-- Email about their parties (invitations, changes, reminders), when the
-- site has outgoing email. On unless the guest turns it off on /me.
ALTER TABLE guests ADD COLUMN IF NOT EXISTS email_notifications BOOLEAN DEFAULT true;
-- Which emails a guest gets, by kind (`EmailKind`). Invitations and changes
-- are on unless they turn them off; reminders and request updates only if
-- they turn them on. A daily or weekly digest of comments is opt-in too.
ALTER TABLE guests ADD COLUMN IF NOT EXISTS email_invites BOOLEAN DEFAULT true;
ALTER TABLE guests ADD COLUMN IF NOT EXISTS email_changes BOOLEAN DEFAULT true;
ALTER TABLE guests ADD COLUMN IF NOT EXISTS email_reminders BOOLEAN DEFAULT false;
ALTER TABLE guests ADD COLUMN IF NOT EXISTS email_requests BOOLEAN DEFAULT false;
-- Someone replied in a comment thread they're in (on unless turned off).
ALTER TABLE guests ADD COLUMN IF NOT EXISTS email_replies BOOLEAN DEFAULT true;
ALTER TABLE guests ADD COLUMN IF NOT EXISTS comment_digest VARCHAR DEFAULT 'off';
ALTER TABLE guests ADD COLUMN IF NOT EXISTS digest_sent_at TIMESTAMP;
-- `email_notifications` was one switch for everything: whoever turned it
-- off gets every kind off (once; the old column is then left alone).
UPDATE guests SET email_invites = false, email_changes = false, email_reminders = false, email_requests = false,
    email_notifications = true WHERE email_notifications = false;

-- Announcements by email, apart from changes. NULL (everyone, until they
-- choose) follows `email_changes`, which used to cover them.
ALTER TABLE guests ADD COLUMN IF NOT EXISTS email_announcements BOOLEAN;

-- Browser notifications (Web Push, see push.rs), by kind like email. They
-- only reach browsers the guest turned them on in (`push_subscriptions`),
-- so every kind is on until they turn it off.
ALTER TABLE guests ADD COLUMN IF NOT EXISTS push_invites BOOLEAN DEFAULT true;
ALTER TABLE guests ADD COLUMN IF NOT EXISTS push_announcements BOOLEAN DEFAULT true;
ALTER TABLE guests ADD COLUMN IF NOT EXISTS push_changes BOOLEAN DEFAULT true;
ALTER TABLE guests ADD COLUMN IF NOT EXISTS push_reminders BOOLEAN DEFAULT true;
ALTER TABLE guests ADD COLUMN IF NOT EXISTS push_requests BOOLEAN DEFAULT true;
ALTER TABLE guests ADD COLUMN IF NOT EXISTS push_replies BOOLEAN DEFAULT true;
-- A browser that turned notifications on: where its push service takes
-- them, and its keys. Tied to the browser's session, so signing out (or a
-- new link signing everyone out) stops them: a subscription whose session
-- is gone is never sent to, and is cleared out.
CREATE TABLE IF NOT EXISTS push_subscriptions (
    endpoint   VARCHAR PRIMARY KEY,
    guest_id   BIGINT NOT NULL,
    session    VARCHAR NOT NULL,
    p256dh     VARCHAR NOT NULL,
    auth       VARCHAR NOT NULL,
    created_at TIMESTAMP NOT NULL
);

-- A host's comment can be an announcement: marked out among the comments,
-- linked from the top of the party, and emailed to the guests.
ALTER TABLE comments ADD COLUMN IF NOT EXISTS announcement BOOLEAN DEFAULT false;
-- A reply: the comment that starts its thread (threads are one level deep).
ALTER TABLE comments ADD COLUMN IF NOT EXISTS parent_id BIGINT;
-- When its author last edited it (NULL: never).
ALTER TABLE comments ADD COLUMN IF NOT EXISTS edited_at TIMESTAMP;
-- When its author deleted it (UTC), which they can undo. A deleted
-- comment with replies still holds its thread's place, without its words.
ALTER TABLE comments ADD COLUMN IF NOT EXISTS deleted_at TIMESTAMP;
-- A note to the hosts with an RSVP ('no nuts, please'); only hosts see it.
ALTER TABLE invitations ADD COLUMN IF NOT EXISTS host_note VARCHAR DEFAULT '';
-- Keep my answer private: other guests don't see my name among who's going.
ALTER TABLE invitations ADD COLUMN IF NOT EXISTS rsvp_private BOOLEAN DEFAULT false;
-- A door or gate code: shown to invited guests on the party's page until it ends, nowhere else.
ALTER TABLE events ADD COLUMN IF NOT EXISTS secret_code VARCHAR DEFAULT '';
-- The host said there's no code: knock or walk in. Says so on the page, so
-- guests don't go looking for one.
ALTER TABLE events ADD COLUMN IF NOT EXISTS no_code BOOLEAN DEFAULT false;
-- An optional password (an Argon2id hash, see password.rs), and wrong tries in a row.
ALTER TABLE guests ADD COLUMN IF NOT EXISTS password_hash VARCHAR;
ALTER TABLE guests ADD COLUMN IF NOT EXISTS password_failures INTEGER DEFAULT 0;
ALTER TABLE guests ADD COLUMN IF NOT EXISTS password_failed_at TIMESTAMP;
-- When the guest last opened the party's page, for 'new since you looked'.
ALTER TABLE invitations ADD COLUMN IF NOT EXISTS seen_at TIMESTAMP;
-- Who's bringing what: things the party needs, and who said they'd bring
-- them (NULL: nobody yet).
CREATE SEQUENCE IF NOT EXISTS bring_items_id_seq;
CREATE TABLE IF NOT EXISTS bring_items (
    id         BIGINT PRIMARY KEY DEFAULT nextval('bring_items_id_seq'),
    event_id   BIGINT NOT NULL,
    what       VARCHAR NOT NULL,
    added_by   BIGINT NOT NULL,
    bringer    BIGINT,
    created_at TIMESTAMP NOT NULL
);
-- When the day-before reminder went out (UTC). Cleared when the time moves.
ALTER TABLE invitations ADD COLUMN IF NOT EXISTS reminded_at TIMESTAMP;
-- When a host last sent the invitation again (UTC): inviting someone who
-- hasn't answered, a while after the last one went out (RESEND_AFTER).
ALTER TABLE invitations ADD COLUMN IF NOT EXISTS resent_at TIMESTAMP;

-- A guest asking an event's hosts to invite someone (who'd get their own
-- invitation, unlike a plus-one). `outcome` is NULL while pending, then
-- 'invited' or 'declined' (at `resolved_at`). Times are UTC.
CREATE SEQUENCE IF NOT EXISTS invite_requests_id_seq;
CREATE TABLE IF NOT EXISTS invite_requests (
    id           BIGINT PRIMARY KEY DEFAULT nextval('invite_requests_id_seq'),
    event_id     BIGINT NOT NULL,
    requested_by BIGINT NOT NULL,
    name         VARCHAR NOT NULL,
    email        VARCHAR,
    created_at   TIMESTAMP NOT NULL,
    resolved_at  TIMESTAMP,
    outcome      VARCHAR CHECK (outcome IN ('invited', 'declined'))
);
CREATE INDEX IF NOT EXISTS invite_requests_event_idx ON invite_requests (event_id);

-- With outgoing email on, a guest's new email address only takes effect
-- once they open the link sent to it. One pending change per guest;
-- `created_at` (UTC) expires it. The guest column rate-limits requests.
CREATE TABLE IF NOT EXISTS email_changes (
    token      VARCHAR PRIMARY KEY,
    guest_id   BIGINT NOT NULL,
    email      VARCHAR NOT NULL,
    created_at TIMESTAMP NOT NULL
);
ALTER TABLE guests ADD COLUMN IF NOT EXISTS email_change_requested_at TIMESTAMP;

-- When the guest's current link was issued (UTC). With PARTY_LINK_DAYS set,
-- a link stops signing anyone in that many days later. Rows from before
-- this column get the time of the upgrade, so no link expires early.
ALTER TABLE guests ADD COLUMN IF NOT EXISTS token_issued_at TIMESTAMP;
-- When the private link last signed a browser in. With PARTY_LINK_DAYS a
-- link expires after that many days unused: since this, or since it was
-- issued if it's never been used.
ALTER TABLE guests ADD COLUMN IF NOT EXISTS token_used_at TIMESTAMP;

-- A new time or place is emailed a few minutes after the last edit
-- (`CHANGE_MAIL_WAIT`), so a host fixing a typo three times sends one email
-- with the final answer. One row per event with edits waiting.
CREATE TABLE IF NOT EXISTS change_mail (
    event_id        BIGINT PRIMARY KEY,
    first_change_id BIGINT NOT NULL,
    actor           BIGINT,
    due_at          TIMESTAMP NOT NULL
);

-- A signed-in browser: its cookie holds `token`, never the guest's link, so
-- a link can expire (or be replaced) without signing anyone out. A session
-- ends when its guest gets a new link, signs out, or after
-- `SESSION_IDLE` without use. Times are UTC.
CREATE TABLE IF NOT EXISTS sessions (
    token        VARCHAR PRIMARY KEY,
    guest_id     BIGINT NOT NULL,
    created_at   TIMESTAMP NOT NULL,
    last_used_at TIMESTAMP NOT NULL
);
CREATE INDEX IF NOT EXISTS sessions_guest_idx ON sessions (guest_id);

-- Passkeys (see passkey.rs): the public half of each, by credential ID.
-- `passkey_handle` is the random user ID devices file a guest's passkeys
-- under (never their guest ID or email).
ALTER TABLE guests ADD COLUMN IF NOT EXISTS passkey_handle VARCHAR;
CREATE SEQUENCE IF NOT EXISTS passkeys_id_seq;
CREATE TABLE IF NOT EXISTS passkeys (
    id            BIGINT PRIMARY KEY DEFAULT nextval('passkeys_id_seq'),
    guest_id      BIGINT NOT NULL,
    credential_id VARCHAR NOT NULL UNIQUE,
    public_key    VARCHAR NOT NULL,
    sign_count    BIGINT NOT NULL DEFAULT 0,
    name          VARCHAR NOT NULL DEFAULT '',
    created_at    TIMESTAMP NOT NULL,
    last_used_at  TIMESTAMP
);
-- Each passkey ceremony's challenge, used once, within PASSKEY_CHALLENGE_LIFE.
-- guest_id is set when adding a passkey, NULL when signing in.
-- The last reply email each guest got about each thread: one per thread
-- until they look at the party again (invitations.seen_at).
CREATE TABLE IF NOT EXISTS reply_mails (
    guest_id BIGINT NOT NULL,
    root_id  BIGINT NOT NULL,
    sent_at  TIMESTAMP NOT NULL,
    PRIMARY KEY (guest_id, root_id)
);
CREATE TABLE IF NOT EXISTS passkey_challenges (
    id         VARCHAR PRIMARY KEY,
    guest_id   BIGINT,
    challenge  VARCHAR NOT NULL,
    created_at TIMESTAMP NOT NULL
);
";

pub fn init(c: &mut Connection) -> anyhow::Result<()> {
    // Only does anything in the browser demo. Too late for `c` itself
    // (registering only reaches databases opened after it; demo::start does
    // it first), but covers every later one.
    crate::platform::register_duckdb_extensions();
    c.execute_batch(SCHEMA)?;
    migrate_notes_to_comments(c)?;
    backfill_feed_columns(c)?;
    Ok(())
}

/// Fills `guests.feed_token` and `invitations.invited_at` on rows from
/// before those columns existed. A no-op once done.
fn backfill_feed_columns(c: &mut Connection) -> anyhow::Result<()> {
    let t = c.transaction()?;
    let missing: Vec<i64> = {
        let mut stmt = t.prepare("SELECT id FROM guests WHERE feed_token IS NULL")?;
        let rows = stmt.query_map([], |r| r.get(0))?;
        rows.collect::<Result<_, _>>()?
    };
    for id in &missing {
        t.execute(
            "UPDATE guests SET feed_token = ? WHERE id = ?",
            params![new_token(), id],
        )?;
    }
    t.execute(
        "UPDATE invitations SET invited_at = CAST(? AS TIMESTAMP) WHERE invited_at IS NULL",
        [utc_civil(crate::clock::now()).to_string()],
    )?;
    t.execute(
        "UPDATE guests SET token_issued_at = CAST(? AS TIMESTAMP) WHERE token_issued_at IS NULL",
        [utc_civil(crate::clock::now()).to_string()],
    )?;
    // Calendars had the feed's address until rc4: existing subscriptions
    // keep working until the guest resets one of them.
    t.execute(
        "UPDATE guests SET calendar_token = feed_token WHERE calendar_token IS NULL",
        [],
    )?;
    t.commit()?;
    c.execute_batch(
        "CREATE UNIQUE INDEX IF NOT EXISTS guests_feed_token_idx ON guests (feed_token); \
         CREATE UNIQUE INDEX IF NOT EXISTS guests_calendar_token_idx ON guests (calendar_token)",
    )?;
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
        [utc_civil(crate::clock::now()).to_string()],
    )?;
    t.execute_batch("ALTER TABLE invitations DROP COLUMN note")?;
    t.commit()?;
    tracing::info!("moved {moved} RSVP notes into private comments");
    Ok(())
}

const DEFAULT_HOST_KEY: &str = "default_host_id";
/// The CSS framework, as given to `party-time css set` (see `css.rs`).
pub const CSS_KEY: &str = "css";

pub fn get_setting(c: &Connection, key: &str) -> anyhow::Result<Option<String>> {
    Ok(
        c.query_row("SELECT value FROM settings WHERE key = ?", [key], |r| {
            r.get(0)
        })
        .optional()?,
    )
}

pub fn set_setting(c: &Connection, key: &str, value: &str) -> anyhow::Result<()> {
    c.execute(
        "INSERT INTO settings (key, value) VALUES (?, ?) \
         ON CONFLICT (key) DO UPDATE SET value = excluded.value",
        [key, value],
    )?;
    Ok(())
}

/// The host new events get when none is named. `None` until
/// `party-time init` has run.
pub fn default_host(c: &Connection) -> anyhow::Result<Option<Guest>> {
    let id = get_setting(c, DEFAULT_HOST_KEY)?;
    match id {
        Some(id) => get_guest(c, id.parse()?),
        None => Ok(None),
    }
}

/// Who `init` should make the default host.
pub enum HostSpec {
    New { name: String, email: Option<String> },
    Existing(i64),
}

pub enum InitOutcome {
    Initialized { host: Guest, events_assigned: usize },
    AlreadyInitialized(Guest),
    NoSuchGuest(i64),
    EmailTaken(Guest),
}

/// Sets up the schema and the default host. Events from before hosts
/// existed are given to that host, who is RSVP'd "yes" to them.
pub fn initialize(c: &mut Connection, host: HostSpec) -> anyhow::Result<InitOutcome> {
    init(c)?;
    if let Some(existing) = default_host(c)? {
        return Ok(InitOutcome::AlreadyInitialized(existing));
    }
    let t = c.transaction()?;
    let host = match host {
        HostSpec::Existing(id) => match get_guest(&t, id)? {
            Some(g) => g,
            None => return Ok(InitOutcome::NoSuchGuest(id)),
        },
        HostSpec::New { name, email } => match create_guest_in(&t, &name, email.as_deref())? {
            CreateGuest::Created(g) => g,
            CreateGuest::EmailTaken(g) => return Ok(InitOutcome::EmailTaken(g)),
        },
    };
    t.execute(
        "INSERT INTO settings (key, value) VALUES (?, ?)",
        params![DEFAULT_HOST_KEY, host.id.to_string()],
    )?;
    // The admin can always plan parties on the site too.
    t.execute(
        "UPDATE guests SET can_create_events = true WHERE id = ?",
        [host.id],
    )?;
    let orphans = hostless_events(&t)?;
    for event_id in &orphans {
        make_host(&t, *event_id, host.id)?;
    }
    t.commit()?;
    Ok(InitOutcome::Initialized {
        host,
        events_assigned: orphans.len(),
    })
}

const HOSTLESS_EVENTS: &str = "SELECT e.id FROM events e WHERE NOT EXISTS \
     (SELECT 1 FROM invitations h WHERE h.event_id = e.id AND h.host)";

fn hostless_events(c: &Connection) -> anyhow::Result<Vec<i64>> {
    let mut stmt = c.prepare(HOSTLESS_EVENTS)?;
    let rows = stmt.query_map([], |r| r.get(0))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Why the server can't start yet, if anything.
pub fn not_ready_reason(c: &Connection) -> anyhow::Result<Option<String>> {
    if default_host(c)?.is_none() {
        return Ok(Some("no default host yet".into()));
    }
    let orphans = hostless_events(c)?.len();
    if orphans > 0 {
        return Ok(Some(format!("{orphans} events have no host")));
    }
    Ok(None)
}

/// Makes the guest a host of the event: invited, flagged as host and
/// RSVP'd "yes".
fn make_host(c: &Connection, event_id: i64, guest_id: i64) -> anyhow::Result<()> {
    c.execute(
        "INSERT INTO invitations (event_id, guest_id, response, responded_at, host, invited_at) \
         VALUES (?, ?, 'yes', CAST(? AS TIMESTAMPTZ), true, CAST(? AS TIMESTAMP)) \
         ON CONFLICT (event_id, guest_id) DO UPDATE \
         SET host = true, response = 'yes', responded_at = excluded.responded_at",
        params![
            event_id,
            guest_id,
            crate::clock::now().to_string(),
            utc_civil(crate::clock::now()).to_string()
        ],
    )?;
    Ok(())
}

pub enum HostChange {
    Done(Guest),
    NoSuchEvent,
    NoSuchGuest,
    /// Removing them would leave the event without a host.
    LastHost(Guest),
    /// `remove_host` on someone who isn't a host.
    NotAHost(Guest),
}

/// Adds a host to an event, inviting them if they weren't already.
pub fn add_host(c: &mut Connection, event_id: i64, guest_id: i64) -> anyhow::Result<HostChange> {
    let t = c.transaction()?;
    if !event_exists(&t, event_id)? {
        return Ok(HostChange::NoSuchEvent);
    }
    let Some(guest) = get_guest(&t, guest_id)? else {
        return Ok(HostChange::NoSuchGuest);
    };
    make_host(&t, event_id, guest_id)?;
    t.commit()?;
    Ok(HostChange::Done(guest))
}

/// Stops a guest hosting an event. They stay invited, keeping their RSVP.
pub fn remove_host(c: &mut Connection, event_id: i64, guest_id: i64) -> anyhow::Result<HostChange> {
    let t = c.transaction()?;
    if !event_exists(&t, event_id)? {
        return Ok(HostChange::NoSuchEvent);
    }
    let Some(guest) = get_guest(&t, guest_id)? else {
        return Ok(HostChange::NoSuchGuest);
    };
    let (is_host, hosts): (bool, i64) = t.query_row(
        "SELECT coalesce(bool_or(guest_id = ? AND host), false), count(*) FILTER (WHERE host) \
         FROM invitations WHERE event_id = ?",
        [guest_id, event_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    if !is_host {
        return Ok(HostChange::NotAHost(guest));
    }
    if hosts <= 1 {
        return Ok(HostChange::LastHost(guest));
    }
    t.execute(
        "UPDATE invitations SET host = false WHERE event_id = ? AND guest_id = ?",
        [event_id, guest_id],
    )?;
    t.commit()?;
    Ok(HostChange::Done(guest))
}

fn event_exists(c: &Connection, event_id: i64) -> anyhow::Result<bool> {
    Ok(c.query_row(
        "SELECT count(*) > 0 FROM events WHERE id = ?",
        [event_id],
        |r| r.get(0),
    )?)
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
    /// Host names, alphabetical.
    pub hosts: Vec<String>,
    /// Called off with `party-time event cancel` (and not restored).
    #[serde(default)]
    pub cancelled: bool,
    /// How many people each guest may bring (0: nobody).
    #[serde(default)]
    pub plus_one_limit: i64,
    /// When the host would like answers by, if they said.
    #[serde(default)]
    pub rsvp_by: Option<DateTime>,
}

/// "1 person", "3 people".
pub fn people(n: i64) -> String {
    if n == 1 {
        "1 person".into()
    } else {
        format!("{n} people")
    }
}

/// How many people a guest may bring to a new event, unless its host says.
pub const DEFAULT_PLUS_ONES: i64 = 1;
/// The most a host can allow.
pub const MAX_PLUS_ONES: i64 = 20;

impl Event {
    /// When the event is over. Events without an end time are treated as
    /// over once they start.
    pub fn over_at(&self) -> DateTime {
        self.ends_at.unwrap_or(self.starts_at)
    }

    /// Until when guests see the party's secret code: its end, or
    /// `SECRET_WITHOUT_END` after it starts if it has no end time (late
    /// arrivals still need the door code).
    pub fn secret_until(&self) -> DateTime {
        self.ends_at.unwrap_or_else(|| {
            self.starts_at
                .checked_add(SECRET_WITHOUT_END)
                .unwrap_or(self.starts_at)
        })
    }
}

/// How long a party with no end time shows its secret code after it starts.
pub const SECRET_WITHOUT_END: jiff::SignedDuration = jiff::SignedDuration::from_hours(12);

/// A party's secret code, or the host's word that none is needed. Kept out
/// of `Event` on purpose, so emails, feeds, calendars and exports can't
/// include it by accident.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoorCode {
    /// Empty: none set.
    #[serde(default)]
    pub code: String,
    /// The host said guests don't need one. Never set alongside a code.
    #[serde(default)]
    pub none_needed: bool,
}

pub fn event_secret(c: &Connection, event_id: i64) -> anyhow::Result<DoorCode> {
    Ok(c.query_row(
        "SELECT coalesce(secret_code, ''), coalesce(no_code, false) FROM events WHERE id = ?",
        [event_id],
        |r| {
            Ok(DoorCode {
                code: r.get(0)?,
                none_needed: r.get(1)?,
            })
        },
    )
    .optional()?
    .unwrap_or_default())
}

/// Saves the code; `none_needed` only counts when there's no code.
pub fn set_event_secret(
    c: &Connection,
    event_id: i64,
    code: &str,
    none_needed: bool,
) -> anyhow::Result<()> {
    let code = code.trim();
    c.execute(
        "UPDATE events SET secret_code = ?, no_code = ? WHERE id = ?",
        params![code, none_needed && code.is_empty(), event_id],
    )?;
    Ok(())
}

/// The SQL equivalent of `Event::over_at`.
const OVER_AT: &str = "coalesce(e.ends_at, e.starts_at)";

/// DuckDB TIMESTAMP <-> jiff goes through ISO 8601 text, which both sides
/// parse and print without loss at second precision.
const SQL_ISO: &str = "'%Y-%m-%dT%H:%M:%S'";

fn event_cols() -> String {
    format!(
        "e.id, e.title, strftime(e.starts_at, {SQL_ISO}), strftime(e.ends_at, {SQL_ISO}), \
         e.location, e.description, \
         (SELECT string_agg(hg.name, '{HOST_SEP}' ORDER BY hg.name, hg.id) \
            FROM invitations hi JOIN guests hg ON hg.id = hi.guest_id \
           WHERE hi.event_id = e.id AND hi.host), \
         e.cancelled_at IS NOT NULL, coalesce(e.plus_one_limit, 0), strftime(e.rsvp_by, {SQL_ISO})"
    )
}

/// Joins host names in SQL and splits them in Rust. The ASCII unit
/// separator won't appear in a name typed at the CLI.
const HOST_SEP: &str = "\u{1f}";
/// How many columns `event_cols` produces; later columns start here.
const EVENT_COL_COUNT: usize = 10;

fn parse_datetime(r: &Row<'_>, idx: usize) -> duckdb::Result<Option<DateTime>> {
    let Some(text) = r.get::<_, Option<String>>(idx)? else {
        return Ok(None);
    };
    text.parse()
        .map(Some)
        .map_err(|e| duckdb::Error::FromSqlConversionFailure(idx, Type::Text, Box::new(e)))
}

fn event_from_row(r: &Row<'_>) -> duckdb::Result<Event> {
    event_from_row_at(r, 0)
}

/// `event_from_row` for `event_cols` starting at column `at`.
fn event_from_row_at(r: &Row<'_>, at: usize) -> duckdb::Result<Event> {
    Ok(Event {
        id: r.get(at)?,
        title: r.get(at + 1)?,
        starts_at: parse_datetime(r, at + 2)?.ok_or(duckdb::Error::InvalidColumnType(
            at + 2,
            "starts_at".into(),
            Type::Null,
        ))?,
        ends_at: parse_datetime(r, at + 3)?,
        location: r.get(at + 4)?,
        description: r.get(at + 5)?,
        hosts: r
            .get::<_, Option<String>>(at + 6)?
            .map(|names| names.split(HOST_SEP).map(str::to_string).collect())
            .unwrap_or_default(),
        cancelled: r.get(at + 7)?,
        plus_one_limit: r.get(at + 8)?,
        rsvp_by: parse_datetime(r, at + 9)?,
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Guest {
    pub id: i64,
    pub name: String,
    pub email: Option<String>,
    #[serde(skip_serializing)]
    pub token: String,
    /// Read-only secret for the guest's Atom feed URL.
    #[serde(skip_serializing, default)]
    pub feed_token: String,
    /// Read-only secret for their calendar subscription URL, separate from
    /// the feed's so either can be reset alone.
    #[serde(skip_serializing, default)]
    pub calendar_token: String,
    /// The admin lets them create parties on the site.
    #[serde(default)]
    pub can_create_events: bool,
    /// The host who added them on the site; `None` if the admin did.
    #[serde(default)]
    pub added_by: Option<i64>,
    /// They've opened their first link (only tracked for host-added guests).
    #[serde(default)]
    pub claimed: bool,
}

impl Guest {
    /// Their current link was seen by the host who added them.
    pub fn needs_claim(&self) -> bool {
        self.added_by.is_some() && !self.claimed
    }
}

const GUEST_COLS: &str = "id, name, email, token, feed_token, coalesce(can_create_events, false), added_by, claimed_at IS NOT NULL, \
     coalesce(calendar_token, feed_token)";
/// `GUEST_COLS` for a query that aliases `guests` as `g`.
const GUEST_COLS_G: &str = "g.id, g.name, g.email, g.token, g.feed_token, coalesce(g.can_create_events, false), \
     g.added_by, g.claimed_at IS NOT NULL, coalesce(g.calendar_token, g.feed_token)";
/// How many columns `guest_from_row` reads; later columns start here.
const GUEST_COL_COUNT: usize = 9;

fn guest_from_row(r: &Row<'_>) -> duckdb::Result<Guest> {
    Ok(Guest {
        id: r.get(0)?,
        name: r.get(1)?,
        email: r.get(2)?,
        token: r.get(3)?,
        feed_token: r.get(4)?,
        can_create_events: r.get(5)?,
        added_by: r.get(6)?,
        claimed: r.get(7)?,
        calendar_token: r.get(8)?,
    })
}

/// One of a guest's invitations, with their current answer.
#[derive(Debug, Clone, Serialize)]
pub struct GuestInvite {
    pub event: Event,
    pub response: Option<String>,
    /// How many people this guest is bringing, and who (free text).
    pub plus_ones: i64,
    pub plus_one_names: String,
    pub counts: RsvpCounts,
    /// This guest is one of the event's hosts.
    pub is_host: bool,
    /// Their note to the hosts with their RSVP.
    pub host_note: String,
    /// They asked that other guests not see their name among who's going.
    pub rsvp_private: bool,
}

/// How many invitees have answered each way.
#[derive(Debug, Clone, Copy, Default, Serialize)]
pub struct RsvpCounts {
    pub yes: i64,
    pub no: i64,
    pub maybe: i64,
    /// People the "yes" guests are bringing.
    pub plus_ones: i64,
}

/// Who's going, as a guest (not a host) sees it: the names of those who
/// said yes and didn't keep it private, and how many more people are
/// coming (their plus-ones, and everyone who kept their answer private).
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct Going {
    pub names: Vec<String>,
    pub more: i64,
}

impl Going {
    /// `viewer` counts as named ("you") whatever they chose: it's their own answer.
    pub fn from_rsvps(rsvps: &[Rsvp], viewer: i64) -> Self {
        let mut going = Going::default();
        for r in rsvps
            .iter()
            .filter(|r| r.response.as_deref() == Some("yes"))
        {
            going.more += r.plus_ones.max(0);
            if r.guest.id == viewer {
                going.names.insert(0, "you".to_string());
            } else if r.private {
                going.more += 1;
            } else {
                going.names.push(r.guest.name.clone());
            }
        }
        going
    }
}

/// One guest's answer for an event, for the host.
#[derive(Debug, Clone)]
pub struct Rsvp {
    pub guest: Guest,
    pub response: Option<String>,
    pub is_host: bool,
    /// When they last answered (hosts: when they became host).
    pub responded_at: Option<Timestamp>,
    /// Who they're bringing (only when they said yes).
    pub plus_ones: i64,
    pub plus_one_names: String,
    /// Their note to the hosts.
    pub host_note: String,
    /// Other guests don't see their name among who's going.
    pub private: bool,
}

pub const RESPONSES: [&str; 3] = ["yes", "no", "maybe"];

pub struct NewEventRow<'a> {
    pub title: &'a str,
    pub starts_at: DateTime,
    pub ends_at: Option<DateTime>,
    pub location: &'a str,
    pub description: &'a str,
    pub plus_one_limit: i64,
    pub rsvp_by: Option<DateTime>,
    /// Guest IDs of the hosts. Empty means just the default host.
    pub host_ids: &'a [i64],
    /// The guest who made it on the site (`None`: the admin, via the CLI).
    pub created_by: Option<i64>,
}

pub enum CreateEvent {
    Created(Event),
    NoSuchHost(i64),
    /// `init` hasn't run, so there's no default host to fall back on.
    NoDefaultHost,
}

/// Creates an event with its hosts, each RSVP'd "yes".
pub fn create_event(c: &mut Connection, new: NewEventRow<'_>) -> anyhow::Result<CreateEvent> {
    let t = c.transaction()?;
    let mut host_ids = new.host_ids.to_vec();
    if host_ids.is_empty() {
        match default_host(&t)? {
            Some(h) => host_ids.push(h.id),
            None => return Ok(CreateEvent::NoDefaultHost),
        }
    }
    host_ids.sort_unstable();
    host_ids.dedup();
    for &id in &host_ids {
        if get_guest(&t, id)?.is_none() {
            return Ok(CreateEvent::NoSuchHost(id));
        }
    }
    let id: i64 = t.query_row(
        "INSERT INTO events (title, starts_at, ends_at, location, description, created_by, plus_one_limit, rsvp_by) \
         VALUES (?, CAST(? AS TIMESTAMP), CAST(? AS TIMESTAMP), ?, ?, ?, ?, CAST(? AS TIMESTAMP)) RETURNING id",
        params![
            new.title,
            new.starts_at.to_string(),
            new.ends_at.map(|e| e.to_string()),
            new.location,
            new.description,
            new.created_by,
            new.plus_one_limit.clamp(0, MAX_PLUS_ONES),
            new.rsvp_by.map(|d| d.to_string()),
        ],
        |r| r.get(0),
    )?;
    for &host_id in &host_ids {
        make_host(&t, id, host_id)?;
    }
    t.commit()?;
    let event = get_event(c, id)?
        .ok_or_else(|| anyhow::anyhow!("event {id} vanished right after insert"))?;
    Ok(CreateEvent::Created(event))
}

pub fn get_event(c: &Connection, id: i64) -> anyhow::Result<Option<Event>> {
    Ok(c.query_row(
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
    let outcome = create_guest_in(&t, name, email)?;
    t.commit()?;
    Ok(outcome)
}

/// `create_guest` for a caller that already holds a transaction.
fn create_guest_in(c: &Connection, name: &str, email: Option<&str>) -> anyhow::Result<CreateGuest> {
    if let Some(email) = email {
        let existing = c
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
    let guest = c.query_row(
        &format!(
            "INSERT INTO guests (name, email, token, feed_token, calendar_token, token_issued_at) \
             VALUES (?, ?, ?, ?, ?, CAST(? AS TIMESTAMP)) RETURNING {GUEST_COLS}"
        ),
        params![
            name,
            email,
            new_token(),
            new_token(),
            new_token(),
            utc_civil(crate::clock::now()).to_string()
        ],
        guest_from_row,
    )?;
    Ok(CreateGuest::Created(guest))
}

pub fn get_guest(c: &Connection, id: i64) -> anyhow::Result<Option<Guest>> {
    Ok(c.query_row(
        &format!("SELECT {GUEST_COLS} FROM guests WHERE id = ?"),
        [id],
        guest_from_row,
    )
    .optional()?)
}

/// Every guest, with how many events they're invited to.
pub fn list_guests(c: &mut Connection) -> anyhow::Result<Vec<(Guest, i64)>> {
    let mut stmt = c.prepare(&format!(
        "SELECT {GUEST_COLS_G}, count(i.event_id) \
         FROM guests g LEFT JOIN invitations i ON i.guest_id = g.id \
         GROUP BY ALL ORDER BY g.name, g.id"
    ))?;
    let rows = stmt.query_map([], |r| Ok((guest_from_row(r)?, r.get(GUEST_COL_COUNT)?)))?;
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
    if !event_exists(&t, event_id)? {
        return Ok(InviteOutcome::NoSuchEvent);
    }
    let Some(guest) = get_guest(&t, guest_id)? else {
        return Ok(InviteOutcome::NoSuchGuest);
    };
    let inserted = invite_in(&t, event_id, guest_id)?;
    t.commit()?;
    Ok(if inserted {
        InviteOutcome::Invited(guest)
    } else {
        InviteOutcome::AlreadyInvited(guest)
    })
}

/// Adds an invitation; false if they were already invited.
fn invite_in(c: &Connection, event_id: i64, guest_id: i64) -> anyhow::Result<bool> {
    let inserted = c.execute(
        "INSERT OR IGNORE INTO invitations (event_id, guest_id, invited_at) \
         VALUES (?, ?, CAST(? AS TIMESTAMP))",
        params![
            event_id,
            guest_id,
            utc_civil(crate::clock::now()).to_string()
        ],
    )?;
    Ok(inserted == 1)
}

/// One person a host typed into "Invite people": an email, and a name for
/// anyone who isn't a guest yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostInviteRow {
    pub line: usize,
    pub name: Option<String>,
    pub email: String,
}

pub struct HostInvited {
    pub guest: Guest,
    /// A new guest made for this invitation: the host sends them their link.
    pub created: bool,
    pub already_invited: bool,
    /// Already invited, but they hadn't answered and the last invitation
    /// went out `RESEND_AFTER` ago or more, so it goes out again.
    pub resent: bool,
}

/// How long after an invitation went out a host inviting the same person
/// again sends it again, if they haven't answered. Sooner, it's taken for
/// a slip, so resubmitting a list doesn't email everyone twice.
pub const RESEND_AFTER: jiff::SignedDuration = jiff::SignedDuration::from_hours(3 * 24);
pub const RESEND_AFTER_TEXT: &str = "3 days";

/// For a guest who was already invited: sends the invitation again (notes
/// it, for the caller to email) if they haven't answered, aren't a host,
/// get invitations by email or in a browser, and the last one went out
/// `RESEND_AFTER` ago.
fn resend_if_due(c: &Connection, event_id: i64, guest_id: i64) -> anyhow::Result<bool> {
    let now = crate::clock::now();
    let due = utc_civil(now.checked_sub(RESEND_AFTER)?).to_string();
    let updated = c.execute(
        &format!(
            "UPDATE invitations SET resent_at = CAST(? AS TIMESTAMP) \
             WHERE event_id = ? AND guest_id = ? AND response IS NULL AND NOT coalesce(host, false) \
               AND coalesce(resent_at, invited_at, TIMESTAMP '1970-01-01') <= CAST(? AS TIMESTAMP) \
               AND guest_id IN (SELECT g.id FROM guests g WHERE {} OR {})",
            EmailKind::Invites.by_email(),
            EmailKind::Invites.by_push(),
        ),
        params![utc_civil(now).to_string(), event_id, guest_id, due],
    )?;
    Ok(updated > 0)
}

pub enum HostInviteOutcome {
    Done(Vec<HostInvited>),
    /// Not invited, or invited but not a host: same answer, so it doesn't
    /// reveal the event.
    NotHost,
    /// Over or cancelled: nothing to invite people to.
    Closed,
    /// Nothing was changed; the message names the line at fault.
    Rejected(String),
}

/// Invites people to an event on behalf of one of its hosts, matching them
/// by email (case-insensitively) and creating guests for new emails. All
/// or nothing.
///
/// With `resend` (the site sends email), someone already invited who
/// hasn't answered gets the invitation again (see `RESEND_AFTER`).
pub fn host_invite(
    c: &mut Connection,
    event_id: i64,
    host_id: i64,
    rows: &[HostInviteRow],
    now: DateTime,
    resend: bool,
) -> anyhow::Result<HostInviteOutcome> {
    let t = c.transaction()?;
    let state: Option<(bool, bool, bool)> = t
        .query_row(
            &format!(
                "SELECT coalesce(i.host, false), e.cancelled_at IS NOT NULL, {OVER_AT} <= CAST(? AS TIMESTAMP) \
                 FROM invitations i JOIN events e ON e.id = i.event_id \
                 WHERE i.event_id = ? AND i.guest_id = ?"
            ),
            params![now.to_string(), event_id, host_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    match state {
        None | Some((false, _, _)) => return Ok(HostInviteOutcome::NotHost),
        Some((true, cancelled, over)) if cancelled || over => return Ok(HostInviteOutcome::Closed),
        Some(_) => {}
    }
    let mut done = Vec::with_capacity(rows.len());
    for row in rows {
        let existing = t
            .query_row(
                &format!("SELECT {GUEST_COLS} FROM guests WHERE lower(email) = lower(?) ORDER BY id LIMIT 1"),
                [&row.email],
                guest_from_row,
            )
            .optional()?;
        let (guest, created) = match existing {
            Some(g) => (g, false),
            None => {
                let Some(name) = row.name.as_deref().map(str::trim).filter(|n| !n.is_empty())
                else {
                    return Ok(HostInviteOutcome::Rejected(format!(
                        "Line {}: {} isn't on the site yet, so add their name too, like \"Their Name <{}>\".",
                        row.line, row.email, row.email
                    )));
                };
                match create_guest_in(&t, name, Some(&row.email))? {
                    CreateGuest::Created(g) => {
                        let g = t.query_row(
                            &format!(
                                "UPDATE guests SET added_by = ? WHERE id = ? RETURNING {GUEST_COLS}"
                            ),
                            params![host_id, g.id],
                            guest_from_row,
                        )?;
                        (g, true)
                    }
                    CreateGuest::EmailTaken(g) => (g, false),
                }
            }
        };
        let inserted = t.execute(
            "INSERT OR IGNORE INTO invitations (event_id, guest_id, invited_at, invited_by) \
             VALUES (?, ?, CAST(? AS TIMESTAMP), ?)",
            params![
                event_id,
                guest.id,
                utc_civil(crate::clock::now()).to_string(),
                host_id
            ],
        )?;
        let resent = inserted == 0 && resend && resend_if_due(&t, event_id, guest.id)?;
        done.push(HostInvited {
            guest,
            created,
            already_invited: inserted == 0,
            resent,
        });
    }
    t.commit()?;
    Ok(HostInviteOutcome::Done(done))
}

/// Another party this host hosted, to invite its guests from.
#[derive(Debug, Clone, Serialize)]
pub struct HostedParty {
    pub id: i64,
    pub title: String,
    pub starts_at: DateTime,
    /// Its guests (not hosts) who aren't invited to the party at hand yet.
    pub to_invite: i64,
}

/// The other parties `host_id` hosted, newest first, that have guests not
/// yet invited to `event_id`.
pub fn hosted_parties(
    c: &Connection,
    host_id: i64,
    event_id: i64,
) -> anyhow::Result<Vec<HostedParty>> {
    let mut stmt = c.prepare(&format!(
        "SELECT e.id, e.title, strftime(e.starts_at, {SQL_ISO}), \
            (SELECT count(*) FROM invitations g WHERE g.event_id = e.id AND NOT coalesce(g.host, false) \
               AND g.guest_id NOT IN (SELECT guest_id FROM invitations WHERE event_id = ?)) AS n \
         FROM invitations h JOIN events e ON e.id = h.event_id \
         WHERE h.guest_id = ? AND coalesce(h.host, false) AND e.id <> ? AND n > 0 \
         ORDER BY e.starts_at DESC, e.id DESC LIMIT 30"
    ))?;
    let rows = stmt.query_map(params![event_id, host_id, event_id], |r| {
        Ok(HostedParty {
            id: r.get(0)?,
            title: r.get(1)?,
            starts_at: parse_datetime(r, 2)?.unwrap_or(DateTime::MIN),
            to_invite: r.get(3)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Invites the guests of another party `host_id` hosted (only those who
/// said yes, with `only_yes`) to `event_id`, which they also host.
pub fn host_invite_from(
    c: &mut Connection,
    event_id: i64,
    host_id: i64,
    from_event: i64,
    only_yes: bool,
    now: DateTime,
    resend: bool,
) -> anyhow::Result<HostInviteOutcome> {
    let hosted: bool = c.query_row(
        "SELECT count(*) > 0 FROM invitations WHERE event_id = ? AND guest_id = ? AND coalesce(host, false)",
        [from_event, host_id],
        |r| r.get(0),
    )?;
    if !hosted {
        return Ok(HostInviteOutcome::NotHost);
    }
    let ids: Vec<i64> = {
        let mut stmt = c.prepare(
            "SELECT guest_id FROM invitations WHERE event_id = ? AND NOT coalesce(host, false) \
               AND (NOT ? OR response = 'yes') ORDER BY guest_id",
        )?;
        stmt.query_map(params![from_event, only_yes], |r| r.get(0))?
            .collect::<Result<_, _>>()?
    };
    host_invite_ids(c, event_id, host_id, &ids, now, resend)
}

/// Invites existing guests by ID on behalf of one of the event's hosts.
fn host_invite_ids(
    c: &mut Connection,
    event_id: i64,
    host_id: i64,
    ids: &[i64],
    now: DateTime,
    resend: bool,
) -> anyhow::Result<HostInviteOutcome> {
    let t = c.transaction()?;
    let state: Option<(bool, bool, bool)> = t
        .query_row(
            &format!(
                "SELECT coalesce(i.host, false), e.cancelled_at IS NOT NULL, {OVER_AT} <= CAST(? AS TIMESTAMP) \
                 FROM invitations i JOIN events e ON e.id = i.event_id \
                 WHERE i.event_id = ? AND i.guest_id = ?"
            ),
            params![now.to_string(), event_id, host_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    match state {
        None | Some((false, _, _)) => return Ok(HostInviteOutcome::NotHost),
        Some((true, cancelled, over)) if cancelled || over => return Ok(HostInviteOutcome::Closed),
        Some(_) => {}
    }
    let mut done = Vec::with_capacity(ids.len());
    for &id in ids {
        let Some(guest) = get_guest(&t, id)? else {
            continue;
        };
        let inserted = t.execute(
            "INSERT OR IGNORE INTO invitations (event_id, guest_id, invited_at, invited_by) \
             VALUES (?, ?, CAST(? AS TIMESTAMP), ?)",
            params![
                event_id,
                guest.id,
                utc_civil(crate::clock::now()).to_string(),
                host_id
            ],
        )?;
        let resent = inserted == 0 && resend && resend_if_due(&t, event_id, guest.id)?;
        done.push(HostInvited {
            guest,
            created: false,
            already_invited: inserted == 0,
            resent,
        });
    }
    t.commit()?;
    Ok(HostInviteOutcome::Done(done))
}

/// One guest to import: matched by ID, then email, then (unique) name, and
/// created when nothing matches.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImportRow {
    /// The CSV line it came from, for messages.
    pub line: u64,
    pub guest_id: Option<i64>,
    pub name: String,
    pub email: Option<String>,
    /// Make them a host of the event (only with an event).
    #[serde(default)]
    pub host: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Matched {
    Created,
    ById,
    ByEmail,
    ByName,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Invited {
    /// No event given: guests only.
    NotAsked,
    Invited,
    AlreadyInvited,
    MadeHost,
    AlreadyHost,
}

pub struct ImportedGuest {
    pub line: u64,
    pub guest: Guest,
    pub matched: Matched,
    pub invited: Invited,
}

pub enum ImportOutcome {
    Done(Vec<ImportedGuest>),
    NoSuchEvent,
    /// Nothing was changed; the message names the line at fault.
    Rejected(String),
}

/// Creates or finds each guest and, with an event, invites them (or makes
/// them a host). All or nothing: any bad row rejects the whole import.
pub fn import_guests(
    c: &mut Connection,
    event_id: Option<i64>,
    rows: &[ImportRow],
) -> anyhow::Result<ImportOutcome> {
    let t = c.transaction()?;
    if let Some(event_id) = event_id
        && !event_exists(&t, event_id)?
    {
        return Ok(ImportOutcome::NoSuchEvent);
    }
    let mut done = Vec::with_capacity(rows.len());
    for row in rows {
        let line = row.line;
        let found = if let Some(id) = row.guest_id {
            match get_guest(&t, id)? {
                Some(g) => Some((g, Matched::ById)),
                None => {
                    return Ok(ImportOutcome::Rejected(format!(
                        "line {line}: no guest with id {id}"
                    )));
                }
            }
        } else if let Some(g) = match &row.email {
            Some(email) => t
                .query_row(
                    &format!("SELECT {GUEST_COLS} FROM guests WHERE email = ?"),
                    [email],
                    guest_from_row,
                )
                .optional()?,
            None => None,
        } {
            Some((g, Matched::ByEmail))
        } else if row.email.is_none() {
            let mut stmt = t.prepare(&format!(
                "SELECT {GUEST_COLS} FROM guests WHERE lower(trim(name)) = lower(trim(?)) ORDER BY id LIMIT 2"
            ))?;
            let same: Vec<Guest> = stmt
                .query_map([&row.name], guest_from_row)?
                .collect::<Result<_, _>>()?;
            match same.len() {
                0 => None,
                1 => same.into_iter().next().map(|g| (g, Matched::ByName)),
                _ => {
                    return Ok(ImportOutcome::Rejected(format!(
                        "line {line}: more than one guest is called {:?}; add a guest_id or email column",
                        row.name
                    )));
                }
            }
        } else {
            None
        };
        let (guest, matched) = match found {
            Some(found) => found,
            None => {
                if row.name.trim().is_empty() {
                    return Ok(ImportOutcome::Rejected(format!(
                        "line {line}: a new guest needs a name"
                    )));
                }
                match create_guest_in(&t, row.name.trim(), row.email.as_deref())? {
                    CreateGuest::Created(g) => (g, Matched::Created),
                    CreateGuest::EmailTaken(g) => (g, Matched::ByEmail),
                }
            }
        };
        let invited = match event_id {
            None => Invited::NotAsked,
            Some(event_id) if row.host => {
                let was_host: Option<bool> = t
                    .query_row(
                        "SELECT coalesce(host, false) FROM invitations WHERE event_id = ? AND guest_id = ?",
                        [event_id, guest.id],
                        |r| r.get(0),
                    )
                    .optional()?;
                if was_host == Some(true) {
                    Invited::AlreadyHost
                } else {
                    make_host(&t, event_id, guest.id)?;
                    Invited::MadeHost
                }
            }
            Some(event_id) => {
                if invite_in(&t, event_id, guest.id)? {
                    Invited::Invited
                } else {
                    Invited::AlreadyInvited
                }
            }
        };
        done.push(ImportedGuest {
            line,
            guest,
            matched,
            invited,
        });
    }
    t.commit()?;
    Ok(ImportOutcome::Done(done))
}

pub fn guest_by_token(c: &mut Connection, token: &str) -> anyhow::Result<Option<Guest>> {
    Ok(c.query_row(
        &format!("SELECT {GUEST_COLS} FROM guests WHERE token = ?"),
        [token],
        guest_from_row,
    )
    .optional()?)
}

fn guest_invite_from_row(r: &Row<'_>) -> duckdb::Result<GuestInvite> {
    Ok(GuestInvite {
        event: event_from_row(r)?,
        response: r.get(EVENT_COL_COUNT)?,
        counts: RsvpCounts {
            yes: r.get(EVENT_COL_COUNT + 1)?,
            no: r.get(EVENT_COL_COUNT + 2)?,
            maybe: r.get(EVENT_COL_COUNT + 3)?,
            plus_ones: r.get(EVENT_COL_COUNT + 5)?,
        },
        is_host: r.get(EVENT_COL_COUNT + 4)?,
        plus_ones: r.get(EVENT_COL_COUNT + 6)?,
        plus_one_names: r.get(EVENT_COL_COUNT + 7)?,
        host_note: r.get(EVENT_COL_COUNT + 8)?,
        rsvp_private: r.get(EVENT_COL_COUNT + 9)?,
    })
}

/// Columns for `guest_invite_from_row`: the event, the guest's own answer,
/// everyone's yes/no/maybe counts, whether the guest hosts it, everyone's
/// plus-ones, then the guest's own. Expects `events e` and `invitations i`
/// in the FROM clause.
fn guest_invite_cols() -> String {
    let count = |answer: &str| {
        format!(
            "(SELECT count(*) FROM invitations x \
              WHERE x.event_id = e.id AND x.response = '{answer}')"
        )
    };
    format!(
        "{}, i.response, {}, {}, {}, coalesce(i.host, false), \
         (SELECT CAST(coalesce(sum(x.plus_ones), 0) AS BIGINT) FROM invitations x \
           WHERE x.event_id = e.id AND x.response = 'yes'), \
         CAST(coalesce(i.plus_ones, 0) AS BIGINT), coalesce(i.plus_one_names, ''), coalesce(i.host_note, ''), \
         coalesce(i.rsvp_private, false)",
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
    Ok(c.query_row(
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
    let rows = stmt.query_map(
        params![guest_id, over_since.to_string()],
        guest_invite_from_row,
    )?;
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
    Cancelled,
    /// More plus-ones than the event allows (its limit).
    TooManyPlusOnes(i64),
}

/// An answer to an invitation. Plus-ones only count with a "yes".
pub struct RsvpAnswer<'a> {
    pub response: &'a str,
    pub plus_ones: i64,
    pub plus_one_names: &'a str,
    /// A note to the hosts (whatever the answer); `None` leaves it as it is.
    pub host_note: Option<&'a str>,
    /// Keep their name off the list of who's going that other guests see.
    pub private: bool,
}

/// Records a guest's answer, unless the event is cancelled or has been
/// over for longer than `grace` at `now`.
pub fn set_rsvp(
    c: &mut Connection,
    event_id: i64,
    guest_id: i64,
    answer: &RsvpAnswer<'_>,
    now: DateTime,
    grace: jiff::SignedDuration,
) -> anyhow::Result<RsvpOutcome> {
    let going = answer.response == "yes";
    let plus_ones = if going { answer.plus_ones.max(0) } else { 0 };
    let names = if going && plus_ones > 0 {
        answer.plus_one_names.trim()
    } else {
        ""
    };
    // Closed once over_at + grace <= now, i.e. over_at <= now - grace.
    let cutoff = now.checked_sub(grace).unwrap_or(DateTime::MIN);
    let t = c.transaction()?;
    let state: Option<(bool, bool, i64)> = t
        .query_row(
            &format!(
                "SELECT {OVER_AT} <= CAST(? AS TIMESTAMP), e.cancelled_at IS NOT NULL, coalesce(e.plus_one_limit, 0) \
                 FROM invitations i JOIN events e ON e.id = i.event_id \
                 WHERE i.event_id = ? AND i.guest_id = ?"
            ),
            params![cutoff.to_string(), event_id, guest_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let outcome = match state {
        None => RsvpOutcome::NotInvited,
        Some((_, true, _)) => RsvpOutcome::Cancelled,
        Some((true, false, _)) => RsvpOutcome::EventOver,
        Some((false, false, limit)) if plus_ones > limit => RsvpOutcome::TooManyPlusOnes(limit),
        Some((false, false, _)) => {
            t.execute(
                "UPDATE invitations SET response = ?, responded_at = CAST(? AS TIMESTAMPTZ), \
                 plus_ones = ?, plus_one_names = ?, host_note = coalesce(?, host_note), rsvp_private = ? \
                 WHERE event_id = ? AND guest_id = ?",
                params![
                    answer.response,
                    crate::clock::now().to_string(),
                    plus_ones,
                    names,
                    answer.host_note.map(str::trim),
                    answer.private,
                    event_id,
                    guest_id
                ],
            )?;
            RsvpOutcome::Saved
        }
    };
    t.commit()?;
    Ok(outcome)
}

pub fn rsvps_for_event(c: &mut Connection, event_id: i64) -> anyhow::Result<Vec<Rsvp>> {
    let mut stmt = c.prepare(
        &format!("SELECT {GUEST_COLS_G}, i.response, coalesce(i.host, false), epoch_us(i.responded_at), \
         CAST(coalesce(i.plus_ones, 0) AS BIGINT), coalesce(i.plus_one_names, ''), coalesce(i.host_note, ''), \
         coalesce(i.rsvp_private, false) \
         FROM invitations i JOIN guests g ON g.id = i.guest_id \
         WHERE i.event_id = ? ORDER BY coalesce(i.host, false) DESC, g.name, g.id"),
    )?;
    let rows = stmt.query_map([event_id], |r| {
        let micros: Option<i64> = r.get(GUEST_COL_COUNT + 2)?;
        Ok(Rsvp {
            guest: guest_from_row(r)?,
            response: r.get(GUEST_COL_COUNT)?,
            is_host: r.get(GUEST_COL_COUNT + 1)?,
            responded_at: micros.and_then(|us| Timestamp::from_microsecond(us).ok()),
            plus_ones: r.get(GUEST_COL_COUNT + 3)?,
            plus_one_names: r.get(GUEST_COL_COUNT + 4)?,
            host_note: r.get(GUEST_COL_COUNT + 5)?,
            private: r.get(GUEST_COL_COUNT + 6)?,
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
    /// Visible only to the author, the hosts and (in a reply) whoever
    /// started the thread.
    pub private: bool,
    /// A host's announcement: marked out among the comments, and emailed.
    pub announcement: bool,
    /// A reply: the comment that starts its thread.
    pub parent_id: Option<i64>,
    /// When its author last edited it.
    pub edited_at: Option<Timestamp>,
    /// Its author deleted it (and can undo that).
    #[serde(default)]
    pub deleted: bool,
}

fn comment_select() -> String {
    format!(
        "SELECT c.id, c.event_id, c.guest_id, g.name, strftime(c.created_at, {SQL_ISO}), \
                c.content, c.private, coalesce(c.announcement, false), c.parent_id, \
                strftime(c.edited_at, {SQL_ISO}), c.deleted_at IS NOT NULL \
         FROM comments c JOIN guests g ON g.id = c.guest_id"
    )
}

fn comment_from_row(r: &Row<'_>) -> duckdb::Result<Comment> {
    let created_utc = parse_datetime(r, 4)?.ok_or(duckdb::Error::InvalidColumnType(
        4,
        "created_at".into(),
        Type::Null,
    ))?;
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
        announcement: r.get(7)?,
        parent_id: r.get(8)?,
        edited_at: parse_datetime(r, 9)?
            .and_then(|d| d.to_zoned_datetime(TimeZone::UTC).ok())
            .map(|z| z.timestamp()),
        deleted: r.get(10)?,
    })
}

/// Replaces a comment's words, if `guest_id` wrote it. Its privacy, thread
/// and announcement stay as they were; it's marked edited. False if it
/// isn't theirs (or doesn't exist).
pub fn edit_comment(
    c: &Connection,
    comment_id: i64,
    guest_id: i64,
    content: &str,
    now: Timestamp,
) -> anyhow::Result<bool> {
    Ok(c.execute(
        "UPDATE comments SET content = ?, edited_at = CAST(? AS TIMESTAMP) \
         WHERE id = ? AND guest_id = ? AND deleted_at IS NULL",
        params![content, utc_civil(now).to_string(), comment_id, guest_id],
    )? == 1)
}

/// Deletes one of the guest's own comments on `event_id`, so that it can be
/// undone (`restore_comment`). False if it isn't theirs, or is already gone.
pub fn delete_comment(
    c: &Connection,
    event_id: i64,
    comment_id: i64,
    guest_id: i64,
    now: Timestamp,
) -> anyhow::Result<bool> {
    Ok(c.execute(
        "UPDATE comments SET deleted_at = CAST(? AS TIMESTAMP) \
         WHERE id = ? AND event_id = ? AND guest_id = ? AND deleted_at IS NULL",
        params![utc_civil(now).to_string(), comment_id, event_id, guest_id],
    )? == 1)
}

/// Undoes `delete_comment`. False if it isn't theirs, or isn't deleted.
pub fn restore_comment(
    c: &Connection,
    event_id: i64,
    comment_id: i64,
    guest_id: i64,
) -> anyhow::Result<bool> {
    Ok(c.execute(
        "UPDATE comments SET deleted_at = NULL \
         WHERE id = ? AND event_id = ? AND guest_id = ? AND deleted_at IS NOT NULL",
        params![comment_id, event_id, guest_id],
    )? == 1)
}

/// One of the guest's own comments (not deleted), to edit.
pub fn own_comment(
    c: &Connection,
    comment_id: i64,
    guest_id: i64,
) -> anyhow::Result<Option<Comment>> {
    Ok(c.query_row(
        &format!(
            "{} WHERE c.id = ? AND c.guest_id = ? AND c.deleted_at IS NULL",
            comment_select()
        ),
        [comment_id, guest_id],
        comment_from_row,
    )
    .optional()?)
}

/// Adds a comment from an invited guest. Returns false if they aren't
/// invited to the event.
/// What `add_comment` did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommentAdded {
    /// Not invited: nothing added.
    NotInvited,
    /// A reply to a comment that isn't on this party, or that they can't see.
    NoSuchComment,
    /// Added; `announcement` if it went up as one (only hosts' do).
    Added { id: i64, announcement: bool },
}

/// A comment to add: what it says, whether only the hosts (and the thread's
/// starter) see it, whether a host wants it as an announcement, and the
/// comment it replies to.
#[derive(Debug, Clone, Copy, Default)]
pub struct NewComment<'a> {
    pub content: &'a str,
    pub private: bool,
    pub announce: bool,
    pub parent: Option<i64>,
}

/// Adds a comment. `announce` makes a host's comment an announcement
/// (ignored for anyone else, and for private comments).
pub fn add_comment(
    c: &mut Connection,
    event_id: i64,
    guest_id: i64,
    new: NewComment<'_>,
    now: Timestamp,
) -> anyhow::Result<CommentAdded> {
    let NewComment {
        content,
        private,
        announce,
        parent,
    } = new;
    let t = c.transaction()?;
    let invite: Option<bool> = t
        .query_row(
            "SELECT coalesce(host, false) FROM invitations WHERE event_id = ? AND guest_id = ?",
            [event_id, guest_id],
            |r| r.get(0),
        )
        .optional()?;
    let Some(is_host) = invite else {
        return Ok(CommentAdded::NotInvited);
    };
    // A reply joins its thread (a reply to a reply joins the same one), and
    // is as private as the thread: in a private one, only its starter and
    // the hosts can reply, and see the replies.
    let (parent, private) = match parent {
        None => (None, private),
        Some(id) => {
            let thread: Option<(i64, i64, bool)> = t
                .query_row(
                    "SELECT coalesce(r.id, c.id), coalesce(r.guest_id, c.guest_id), coalesce(r.private, c.private) \
                     FROM comments c LEFT JOIN comments r ON r.id = c.parent_id \
                     WHERE c.id = ? AND c.event_id = ?",
                    [id, event_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?;
            match thread {
                Some((root, starter, thread_private))
                    if !thread_private || is_host || starter == guest_id =>
                {
                    (Some(root), thread_private)
                }
                _ => return Ok(CommentAdded::NoSuchComment),
            }
        }
    };
    let announcement = announce && is_host && !private && parent.is_none();
    let id: i64 = t.query_row(
        "INSERT INTO comments (event_id, guest_id, created_at, content, private, announcement, parent_id) \
         VALUES (?, ?, CAST(? AS TIMESTAMP), ?, ?, ?, ?) RETURNING id",
        params![event_id, guest_id, utc_civil(now).to_string(), content, private, announcement, parent],
        |r| r.get(0),
    )?;
    t.commit()?;
    Ok(CommentAdded::Added { id, announcement })
}

/// Announcements on these events, oldest first, for calendars.
pub fn announcements(c: &Connection, event_ids: &[i64]) -> anyhow::Result<Vec<Comment>> {
    if event_ids.is_empty() {
        return Ok(Vec::new());
    }
    let placeholders = vec!["?"; event_ids.len()].join(", ");
    let mut stmt = c.prepare(&format!(
        "{} WHERE c.event_id IN ({placeholders}) AND coalesce(c.announcement, false) AND c.deleted_at IS NULL \
         ORDER BY c.created_at, c.id",
        comment_select()
    ))?;
    let rows = stmt.query_map(duckdb::params_from_iter(event_ids.iter()), comment_from_row)?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Something on a party's "who's bringing what" list.
#[derive(Debug, Clone, Serialize)]
pub struct BringItem {
    pub id: i64,
    pub what: String,
    pub added_by: i64,
    /// Who said they'd bring it, if anyone has.
    pub bringer: Option<i64>,
    pub bringer_name: Option<String>,
    pub created_at: Timestamp,
}

/// The most items one party's bring list can have.
pub const MAX_BRING_ITEMS: i64 = 60;

pub fn bring_items(c: &Connection, event_id: i64) -> anyhow::Result<Vec<BringItem>> {
    let mut stmt = c.prepare(&format!(
        "SELECT b.id, b.what, b.added_by, b.bringer, g.name, strftime(b.created_at, {SQL_ISO}) \
         FROM bring_items b LEFT JOIN guests g ON g.id = b.bringer \
         WHERE b.event_id = ? ORDER BY b.id"
    ))?;
    let rows = stmt.query_map([event_id], |r| {
        let created = parse_datetime(r, 5)?
            .and_then(|d| d.to_zoned_datetime(TimeZone::UTC).ok())
            .map(|z| z.timestamp())
            .unwrap_or(Timestamp::UNIX_EPOCH);
        Ok(BringItem {
            id: r.get(0)?,
            what: r.get(1)?,
            added_by: r.get(2)?,
            bringer: r.get(3)?,
            bringer_name: r.get(4)?,
            created_at: created,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// A change to a party's bring list.
pub enum BringAction<'a> {
    /// Add something; `bringing` if the guest is bringing it themselves.
    Add { what: &'a str, bringing: bool },
    /// "I'll bring it" (only if nobody has said so yet).
    Claim(i64),
    /// "Not anymore" (only their own).
    Unclaim(i64),
    /// Take it off the list (whoever added it, or a host).
    Remove(i64),
}

/// Changes a bring list. False when the guest isn't invited, the party is
/// cancelled, the list is full, or the action isn't theirs to take.
pub fn bring(
    c: &mut Connection,
    event_id: i64,
    guest_id: i64,
    action: BringAction<'_>,
    now: Timestamp,
) -> anyhow::Result<bool> {
    let t = c.transaction()?;
    let state: Option<(bool, bool)> = t
        .query_row(
            "SELECT coalesce(i.host, false), e.cancelled_at IS NOT NULL \
             FROM invitations i JOIN events e ON e.id = i.event_id WHERE i.event_id = ? AND i.guest_id = ?",
            [event_id, guest_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((is_host, false)) = state else {
        return Ok(false);
    };
    let changed = match action {
        BringAction::Add { what, bringing } => {
            let what = what.trim();
            let count: i64 = t.query_row(
                "SELECT count(*) FROM bring_items WHERE event_id = ?",
                [event_id],
                |r| r.get(0),
            )?;
            if what.is_empty() || count >= MAX_BRING_ITEMS {
                false
            } else {
                t.execute(
                    "INSERT INTO bring_items (event_id, what, added_by, bringer, created_at) \
                     VALUES (?, ?, ?, ?, CAST(? AS TIMESTAMP))",
                    params![
                        event_id,
                        what,
                        guest_id,
                        bringing.then_some(guest_id),
                        utc_civil(now).to_string()
                    ],
                )? == 1
            }
        }
        BringAction::Claim(id) => t.execute(
            "UPDATE bring_items SET bringer = ? WHERE id = ? AND event_id = ? AND bringer IS NULL",
            params![guest_id, id, event_id],
        )? == 1,
        BringAction::Unclaim(id) => t.execute(
            "UPDATE bring_items SET bringer = NULL WHERE id = ? AND event_id = ? AND bringer = ?",
            params![id, event_id, guest_id],
        )? == 1,
        BringAction::Remove(id) => {
            t.execute(
                "DELETE FROM bring_items WHERE id = ? AND event_id = ? AND (added_by = ? OR ?)",
                params![id, event_id, guest_id, is_host],
            )? == 1
        }
    };
    t.commit()?;
    Ok(changed)
}

/// Records that the guest opened the party's page at `now`, and returns
/// when they last had (None: never).
pub fn mark_seen(
    c: &mut Connection,
    guest_id: i64,
    event_id: i64,
    now: Timestamp,
) -> anyhow::Result<Option<Timestamp>> {
    let t = c.transaction()?;
    let before: Option<String> = t
        .query_row(
            &format!("SELECT strftime(seen_at, {SQL_ISO}) FROM invitations WHERE guest_id = ? AND event_id = ?"),
            [guest_id, event_id],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    t.execute(
        "UPDATE invitations SET seen_at = CAST(? AS TIMESTAMP) WHERE guest_id = ? AND event_id = ?",
        params![utc_civil(now).to_string(), guest_id, event_id],
    )?;
    t.commit()?;
    Ok(before
        .and_then(|s| s.parse::<DateTime>().ok())
        .and_then(|d| d.to_zoned_datetime(TimeZone::UTC).ok())
        .map(|z| z.timestamp()))
}

/// For the party list: per event, how many comments the guest can see that
/// others wrote since they last opened it (all of them if they never have),
/// and whether the party changed (time, place, cancelled) since then.
pub fn unseen(
    c: &Connection,
    guest_id: i64,
    event_ids: &[i64],
) -> anyhow::Result<std::collections::HashMap<i64, (i64, bool)>> {
    if event_ids.is_empty() {
        return Ok(std::collections::HashMap::new());
    }
    let placeholders = vec!["?"; event_ids.len()].join(", ");
    let mut stmt = c.prepare(&format!(
        "SELECT i.event_id, \
            (SELECT count(*) FROM comments cm WHERE cm.event_id = i.event_id AND cm.guest_id <> i.guest_id \
               AND cm.deleted_at IS NULL AND cm.created_at > coalesce(i.seen_at, TIMESTAMP '1970-01-01') \
               AND (NOT cm.private OR coalesce(i.host, false) \
                    OR EXISTS (SELECT 1 FROM comments root WHERE root.id = cm.parent_id AND root.guest_id = i.guest_id))), \
            i.seen_at IS NOT NULL AND EXISTS (SELECT 1 FROM event_changes ch WHERE ch.event_id = i.event_id \
               AND ch.changed_at > i.seen_at) \
         FROM invitations i WHERE i.guest_id = ? AND i.event_id IN ({placeholders})"
    ))?;
    let args = std::iter::once(guest_id).chain(event_ids.iter().copied());
    let rows = stmt.query_map(duckdb::params_from_iter(args), |r| {
        Ok((r.get(0)?, (r.get(1)?, r.get(2)?)))
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Comments on `event_ids` that `guest_id` may see: every public comment,
/// their own private ones, private replies in threads they started, and all
/// private ones on events they host. Only
/// for events they're invited to (hosts always are). Oldest first.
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
           AND (NOT c.private \
                OR c.guest_id = ? \
                OR EXISTS (SELECT 1 FROM comments root WHERE root.id = c.parent_id AND root.guest_id = ?) \
                OR EXISTS (SELECT 1 FROM invitations h \
                           WHERE h.event_id = c.event_id AND h.guest_id = ? AND h.host)) \
         ORDER BY c.created_at, c.id",
        comment_select()
    ))?;
    let args = event_ids
        .iter()
        .copied()
        .chain([guest_id, guest_id, guest_id, guest_id]);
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
/// Lets a guest create parties on the site, or stops them. Parties they
/// already made are unaffected.
/// Allowing a guest also answers any request they made to host.
pub fn set_can_create_events(
    c: &mut Connection,
    guest_id: i64,
    allowed: bool,
) -> anyhow::Result<Option<Guest>> {
    Ok(c.query_row(
        &format!(
            "UPDATE guests SET can_create_events = ?, \
                 host_requested_at = CASE WHEN ? THEN NULL ELSE host_requested_at END \
                 WHERE id = ? RETURNING {GUEST_COLS}"
        ),
        params![allowed, allowed, guest_id],
        guest_from_row,
    )
    .optional()?)
}

/// When the guest asked to host (UTC), if they're waiting on an answer.
pub fn host_request(c: &Connection, guest_id: i64) -> anyhow::Result<Option<DateTime>> {
    let when: Option<Option<String>> = c
        .query_row(
            &format!("SELECT strftime(host_requested_at, {SQL_ISO}) FROM guests WHERE id = ?"),
            [guest_id],
            |r| r.get(0),
        )
        .optional()?;
    Ok(when.flatten().and_then(|w| w.parse().ok()))
}

pub enum AskToHost {
    Asked(Guest),
    /// Already waiting on an answer since then (UTC); they can't ask twice.
    AlreadyAsked(DateTime),
    AlreadyHost,
}

/// Records a guest's request to host parties. One at a time: they can ask
/// again only after the admin has answered (`deny_host`).
pub fn ask_to_host(c: &mut Connection, guest_id: i64) -> anyhow::Result<Option<AskToHost>> {
    let t = c.transaction()?;
    let row: Option<(bool, Option<String>)> = t
        .query_row(
            &format!(
                "SELECT coalesce(can_create_events, false), strftime(host_requested_at, {SQL_ISO}) \
                 FROM guests WHERE id = ?"
            ),
            [guest_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((can_create, asked)) = row else {
        return Ok(None);
    };
    if can_create {
        return Ok(Some(AskToHost::AlreadyHost));
    }
    if let Some(when) = asked.and_then(|w| w.parse().ok()) {
        return Ok(Some(AskToHost::AlreadyAsked(when)));
    }
    let guest = t.query_row(
        &format!(
            "UPDATE guests SET host_requested_at = CAST(? AS TIMESTAMP) WHERE id = ? RETURNING {GUEST_COLS}"
        ),
        params![utc_civil(crate::clock::now()).to_string(), guest_id],
        guest_from_row,
    )?;
    t.commit()?;
    Ok(Some(AskToHost::Asked(guest)))
}

/// Guests waiting on an answer to host, oldest request first, with when
/// they asked (UTC).
pub fn host_requests(c: &Connection) -> anyhow::Result<Vec<(Guest, DateTime)>> {
    let mut stmt = c.prepare(&format!(
        "SELECT {GUEST_COLS}, strftime(host_requested_at, {SQL_ISO}) FROM guests \
         WHERE host_requested_at IS NOT NULL ORDER BY host_requested_at, id"
    ))?;
    let rows = stmt.query_map([], |r| {
        let when: String = r.get(GUEST_COL_COUNT)?;
        Ok((guest_from_row(r)?, when))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (guest, when) = row?;
        out.push((guest, when.parse()?));
    }
    Ok(out)
}

/// Answers a guest's request to host with no, which lets them ask again.
/// None if there's no such guest.
pub fn deny_host(c: &mut Connection, guest_id: i64) -> anyhow::Result<Option<Guest>> {
    Ok(c.query_row(
        &format!("UPDATE guests SET host_requested_at = NULL WHERE id = ? RETURNING {GUEST_COLS}"),
        [guest_id],
        guest_from_row,
    )
    .optional()?)
}

/// The first time a host-added guest opens their link, swaps in a token
/// the host never saw. Returns `None` if it was already claimed (by
/// someone), so the caller treats the old link as used up.
pub fn claim_link(c: &mut Connection, guest_id: i64) -> anyhow::Result<Option<Guest>> {
    Ok(c
        .query_row(
            &format!(
                "UPDATE guests SET token = ?, claimed_at = CAST(? AS TIMESTAMP), token_issued_at = CAST(? AS TIMESTAMP) \
                 WHERE id = ? AND added_by IS NOT NULL AND claimed_at IS NULL RETURNING {GUEST_COLS}"
            ),
            params![new_token(), utc_civil(crate::clock::now()).to_string(), utc_civil(crate::clock::now()).to_string(), guest_id],
            guest_from_row,
        )
        .optional()?)
}

/// How often a guest may make themselves a new link.
pub const SELF_ROTATE_EVERY: jiff::SignedDuration = jiff::SignedDuration::from_mins(5);

pub enum SelfRotate {
    /// Done; the guest with their new token.
    Done(Guest),
    /// Try again after this long.
    TooSoon(jiff::SignedDuration),
}

/// What a guest can replace. They're separate so a new sign-in link doesn't
/// break feed and calendar subscriptions, which are a pain to set up again.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Rotate {
    /// The sign-in link: signs out every other browser.
    Link,
    /// The feed's address.
    Feed,
    /// The calendar's address.
    Calendar,
}

impl Rotate {
    fn columns(self) -> (&'static str, &'static str) {
        match self {
            Rotate::Link => ("token", "token_rotated_at"),
            Rotate::Feed => ("feed_token", "feed_rotated_at"),
            Rotate::Calendar => ("calendar_token", "calendar_rotated_at"),
        }
    }
}

/// A guest replacing their own link or feed/calendar address, each at most
/// once every `SELF_ROTATE_EVERY`.
pub fn self_rotate(
    c: &mut Connection,
    guest_id: i64,
    what: Rotate,
) -> anyhow::Result<Option<SelfRotate>> {
    let (token_col, at_col) = what.columns();
    let t = c.transaction()?;
    let last: Option<Option<String>> = t
        .query_row(
            &format!("SELECT strftime({at_col}, {SQL_ISO}) FROM guests WHERE id = ?"),
            [guest_id],
            |r| r.get(0),
        )
        .optional()?;
    let Some(last) = last else {
        return Ok(None);
    };
    let now = crate::clock::now();
    if let Some(last) = last
        .and_then(|l| l.parse::<DateTime>().ok())
        .and_then(|d| d.to_zoned_datetime(TimeZone::UTC).ok())
    {
        let since = now.duration_since(last.timestamp());
        if since < SELF_ROTATE_EVERY {
            return Ok(Some(SelfRotate::TooSoon(SELF_ROTATE_EVERY - since)));
        }
    }
    // A new link starts its own expiry clock and signs out every browser
    // (the caller signs this one back in).
    let now_utc = utc_civil(now).to_string();
    let guest = t.query_row(
        &format!(
            "UPDATE guests SET {token_col} = ?, {at_col} = CAST(? AS TIMESTAMP) WHERE id = ? RETURNING {GUEST_COLS}"
        ),
        params![new_token(), now_utc, guest_id],
        guest_from_row,
    )?;
    if what == Rotate::Link {
        t.execute(
            "UPDATE guests SET token_issued_at = CAST(? AS TIMESTAMP) WHERE id = ?",
            params![now_utc, guest_id],
        )?;
    }
    if what == Rotate::Link {
        // "Lost your phone?": sign out everywhere, and forget its passkeys.
        t.execute("DELETE FROM sessions WHERE guest_id = ?", [guest_id])?;
        t.execute("DELETE FROM passkeys WHERE guest_id = ?", [guest_id])?;
    }
    t.commit()?;
    Ok(Some(SelfRotate::Done(guest)))
}

/// Trims and lowercases an email; empty means "no email".
pub fn normalize_email(raw: &str) -> Result<Option<String>, &'static str> {
    let email = raw.trim().to_lowercase();
    if email.is_empty() {
        return Ok(None);
    }
    let ok = email.len() <= 254
        && !email.contains(char::is_whitespace)
        && email.split_once('@').is_some_and(|(user, domain)| {
            !user.is_empty() && domain.contains('.') && !domain.contains('@')
        });
    if ok {
        Ok(Some(email))
    } else {
        Err("That doesn't look like an email address.")
    }
}

pub enum UpdateGuest {
    Updated(Guest),
    NotFound,
    /// Emails are unique; this is the guest who already has it.
    EmailTaken(Guest),
}

/// Changes a guest's name and/or email (`Some(None)` removes the email).
/// Callers trim and check them; emails are compared case-insensitively, so
/// `Pat@Example.com` can't sit next to `pat@example.com`.
pub fn update_guest(
    c: &mut Connection,
    guest_id: i64,
    name: Option<&str>,
    email: Option<Option<&str>>,
) -> anyhow::Result<UpdateGuest> {
    let t = c.transaction()?;
    if get_guest(&t, guest_id)?.is_none() {
        return Ok(UpdateGuest::NotFound);
    }
    if let Some(Some(email)) = email {
        let taken = t
            .query_row(
                &format!(
                    "SELECT {GUEST_COLS} FROM guests WHERE lower(email) = lower(?) AND id <> ?"
                ),
                params![email, guest_id],
                guest_from_row,
            )
            .optional()?;
        if let Some(other) = taken {
            return Ok(UpdateGuest::EmailTaken(other));
        }
    }
    if let Some(name) = name {
        t.execute(
            "UPDATE guests SET name = ? WHERE id = ?",
            params![name, guest_id],
        )?;
    }
    if let Some(email) = email {
        t.execute(
            "UPDATE guests SET email = ? WHERE id = ?",
            params![email, guest_id],
        )?;
        // An older confirmation link mustn't overwrite this later.
        t.execute("DELETE FROM email_changes WHERE guest_id = ?", [guest_id])?;
    }
    let guest = get_guest(&t, guest_id)?.expect("checked above");
    t.commit()?;
    Ok(UpdateGuest::Updated(guest))
}

/// How long a confirmation link for a new email address works.
pub const EMAIL_CHANGE_VALID: jiff::SignedDuration = jiff::SignedDuration::from_hours(24);
/// How often a guest can ask for one (each sends an email).
pub const EMAIL_CHANGE_EVERY: jiff::SignedDuration = jiff::SignedDuration::from_mins(2);

pub enum RequestEmailChange {
    /// Send this token to the new address.
    Pending {
        token: String,
    },
    /// Another guest has this address. (Callers answer exactly as for
    /// `Pending`, so the form doesn't reveal who's on the site.)
    Taken,
    TooSoon(jiff::SignedDuration),
    NotFound,
}

/// Records that a guest wants a new email address, replacing any earlier
/// request of theirs. Rate-limited whether or not the address is taken.
pub fn request_email_change(
    c: &mut Connection,
    guest_id: i64,
    email: &str,
) -> anyhow::Result<RequestEmailChange> {
    let t = c.transaction()?;
    let last: Option<Option<String>> = t
        .query_row(
            &format!(
                "SELECT strftime(email_change_requested_at, {SQL_ISO}) FROM guests WHERE id = ?"
            ),
            [guest_id],
            |r| r.get(0),
        )
        .optional()?;
    let Some(last) = last else {
        return Ok(RequestEmailChange::NotFound);
    };
    let now = crate::clock::now();
    if let Some(last) = last
        .and_then(|l| l.parse::<DateTime>().ok())
        .and_then(|d| d.to_zoned_datetime(TimeZone::UTC).ok())
    {
        let since = now.duration_since(last.timestamp());
        if since < EMAIL_CHANGE_EVERY {
            return Ok(RequestEmailChange::TooSoon(EMAIL_CHANGE_EVERY - since));
        }
    }
    let now_utc = utc_civil(now).to_string();
    t.execute(
        "UPDATE guests SET email_change_requested_at = CAST(? AS TIMESTAMP) WHERE id = ?",
        params![now_utc, guest_id],
    )?;
    let taken = t
        .query_row(
            "SELECT 1 FROM guests WHERE lower(email) = lower(?) AND id <> ?",
            params![email, guest_id],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    let outcome = if taken {
        RequestEmailChange::Taken
    } else {
        let token = new_token();
        t.execute("DELETE FROM email_changes WHERE guest_id = ?", [guest_id])?;
        t.execute(
            "INSERT INTO email_changes (token, guest_id, email, created_at) VALUES (?, ?, ?, CAST(? AS TIMESTAMP))",
            params![token, guest_id, email, now_utc],
        )?;
        RequestEmailChange::Pending { token }
    };
    t.commit()?;
    Ok(outcome)
}

/// The guest and new address behind a confirmation link that still works.
pub fn pending_email_change(
    c: &Connection,
    token: &str,
) -> anyhow::Result<Option<(Guest, String)>> {
    let cutoff = utc_civil(crate::clock::now().checked_sub(EMAIL_CHANGE_VALID)?).to_string();
    let row: Option<(i64, String)> = c
        .query_row(
            "SELECT guest_id, email FROM email_changes WHERE token = ? AND created_at > CAST(? AS TIMESTAMP)",
            params![token, cutoff],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((guest_id, email)) = row else {
        return Ok(None);
    };
    Ok(get_guest(c, guest_id)?.map(|g| (g, email)))
}

pub enum ConfirmEmailChange {
    Done(Guest),
    /// Expired, already used, or never existed.
    Invalid,
    /// Someone else took the address since the link was sent.
    Taken,
}

/// Opens a confirmation link: the address becomes the guest's. Single use.
pub fn confirm_email_change(c: &mut Connection, token: &str) -> anyhow::Result<ConfirmEmailChange> {
    let t = c.transaction()?;
    let Some((guest, email)) = pending_email_change(&t, token)? else {
        return Ok(ConfirmEmailChange::Invalid);
    };
    t.execute("DELETE FROM email_changes WHERE guest_id = ?", [guest.id])?;
    let taken = t
        .query_row(
            "SELECT 1 FROM guests WHERE lower(email) = lower(?) AND id <> ?",
            params![email, guest.id],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    let outcome = if taken {
        ConfirmEmailChange::Taken
    } else {
        t.execute(
            "UPDATE guests SET email = ? WHERE id = ?",
            params![email, guest.id],
        )?;
        ConfirmEmailChange::Done(get_guest(&t, guest.id)?.expect("just updated"))
    };
    t.commit()?;
    Ok(outcome)
}

/// A guest asking an event's hosts to invite someone.
#[derive(Debug, Clone, Serialize)]
pub struct InviteRequest {
    pub id: i64,
    pub event_id: i64,
    pub requested_by: i64,
    pub requested_by_name: String,
    pub name: String,
    pub email: Option<String>,
    pub created_at: Timestamp,
    /// None while pending, then "invited" or "declined".
    pub outcome: Option<String>,
}

/// How many requests one guest can have waiting per event.
pub const MAX_PENDING_INVITE_REQUESTS: i64 = 5;

const INVITE_REQUEST_COLS: &str = "r.id, r.event_id, r.requested_by, coalesce(g.name, ''), r.name, r.email, \
     epoch_us(r.created_at), r.outcome";

fn invite_request_from_row(r: &Row<'_>) -> duckdb::Result<InviteRequest> {
    let micros: i64 = r.get(6)?;
    Ok(InviteRequest {
        id: r.get(0)?,
        event_id: r.get(1)?,
        requested_by: r.get(2)?,
        requested_by_name: r.get(3)?,
        name: r.get(4)?,
        email: r.get(5)?,
        created_at: Timestamp::from_microsecond(micros).unwrap_or(Timestamp::UNIX_EPOCH),
        outcome: r.get(7)?,
    })
}

pub enum RequestInvite {
    /// Recorded; tell these hosts.
    Requested(InviteRequest, Vec<Guest>),
    NotInvited,
    /// Over or cancelled.
    Closed,
    TooMany,
    /// That email belongs to someone already invited (their name).
    AlreadyInvited(String),
}

/// A guest asking the hosts to invite `name` (and maybe `email`) to an
/// event they're invited to, while it's still on and upcoming.
pub fn request_invite(
    c: &mut Connection,
    event_id: i64,
    guest_id: i64,
    name: &str,
    email: Option<&str>,
    now: DateTime,
) -> anyhow::Result<RequestInvite> {
    let t = c.transaction()?;
    let state: Option<(bool, bool)> = t
        .query_row(
            &format!(
                "SELECT e.cancelled_at IS NOT NULL, {OVER_AT} <= CAST(? AS TIMESTAMP) \
                 FROM invitations i JOIN events e ON e.id = i.event_id WHERE i.event_id = ? AND i.guest_id = ?"
            ),
            params![now.to_string(), event_id, guest_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    match state {
        None => return Ok(RequestInvite::NotInvited),
        Some((true, _) | (_, true)) => return Ok(RequestInvite::Closed),
        Some(_) => {}
    }
    if let Some(email) = email {
        let invited: Option<String> = t
            .query_row(
                "SELECT g.name FROM guests g JOIN invitations i ON i.guest_id = g.id \
                 WHERE i.event_id = ? AND lower(g.email) = lower(?)",
                params![event_id, email],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(name) = invited {
            return Ok(RequestInvite::AlreadyInvited(name));
        }
    }
    let pending: i64 = t.query_row(
        "SELECT count(*) FROM invite_requests WHERE event_id = ? AND requested_by = ? AND outcome IS NULL",
        params![event_id, guest_id],
        |r| r.get(0),
    )?;
    if pending >= MAX_PENDING_INVITE_REQUESTS {
        return Ok(RequestInvite::TooMany);
    }
    let id: i64 = t.query_row(
        "INSERT INTO invite_requests (event_id, requested_by, name, email, created_at) \
         VALUES (?, ?, ?, ?, CAST(? AS TIMESTAMP)) RETURNING id",
        params![
            event_id,
            guest_id,
            name,
            email,
            utc_civil(crate::clock::now()).to_string()
        ],
        |r| r.get(0),
    )?;
    let request = invite_request(&t, event_id, id)?.expect("just inserted");
    let hosts = event_hosts(&t, event_id)?;
    t.commit()?;
    Ok(RequestInvite::Requested(request, hosts))
}

/// The event's hosts, as guests.
pub fn event_hosts(c: &Connection, event_id: i64) -> anyhow::Result<Vec<Guest>> {
    let mut stmt = c.prepare(&format!(
        "SELECT {GUEST_COLS_G} FROM invitations i JOIN guests g ON g.id = i.guest_id \
         WHERE i.event_id = ? AND i.host ORDER BY g.name, g.id"
    ))?;
    let rows = stmt.query_map([event_id], guest_from_row)?;
    Ok(rows.collect::<Result<_, _>>()?)
}

fn invite_request(c: &Connection, event_id: i64, id: i64) -> anyhow::Result<Option<InviteRequest>> {
    Ok(c
        .query_row(
            &format!(
                "SELECT {INVITE_REQUEST_COLS} FROM invite_requests r LEFT JOIN guests g ON g.id = r.requested_by \
                 WHERE r.event_id = ? AND r.id = ?"
            ),
            params![event_id, id],
            invite_request_from_row,
        )
        .optional()?)
}

/// Requests waiting on the event's hosts, oldest first.
pub fn pending_invite_requests(
    c: &Connection,
    event_id: i64,
) -> anyhow::Result<Vec<InviteRequest>> {
    let mut stmt = c.prepare(&format!(
        "SELECT {INVITE_REQUEST_COLS} FROM invite_requests r LEFT JOIN guests g ON g.id = r.requested_by \
         WHERE r.event_id = ? AND r.outcome IS NULL ORDER BY r.created_at, r.id"
    ))?;
    let rows = stmt.query_map([event_id], invite_request_from_row)?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// A guest's own requests for an event, newest first.
pub fn my_invite_requests(
    c: &Connection,
    event_id: i64,
    guest_id: i64,
) -> anyhow::Result<Vec<InviteRequest>> {
    let mut stmt = c.prepare(&format!(
        "SELECT {INVITE_REQUEST_COLS} FROM invite_requests r LEFT JOIN guests g ON g.id = r.requested_by \
         WHERE r.event_id = ? AND r.requested_by = ? ORDER BY r.created_at DESC, r.id DESC"
    ))?;
    let rows = stmt.query_map(params![event_id, guest_id], invite_request_from_row)?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Answers a pending request ("invited" or "declined"). None if it isn't
/// pending on this event.
pub fn resolve_invite_request(
    c: &mut Connection,
    event_id: i64,
    id: i64,
    outcome: &str,
) -> anyhow::Result<Option<InviteRequest>> {
    let changed = c.execute(
        "UPDATE invite_requests SET outcome = ?, resolved_at = CAST(? AS TIMESTAMP) \
         WHERE event_id = ? AND id = ? AND outcome IS NULL",
        params![
            outcome,
            utc_civil(crate::clock::now()).to_string(),
            event_id,
            id
        ],
    )?;
    if changed == 0 {
        return Ok(None);
    }
    invite_request(c, event_id, id)
}

/// Requests made on events the guest hosts, newest first, with the event's
/// title, for their feed.
pub fn feed_invite_requests(
    c: &Connection,
    host_id: i64,
    limit: usize,
) -> anyhow::Result<Vec<(InviteRequest, String)>> {
    let mut stmt = c.prepare(&format!(
        "SELECT {INVITE_REQUEST_COLS}, e.title FROM invite_requests r \
         LEFT JOIN guests g ON g.id = r.requested_by \
         JOIN events e ON e.id = r.event_id \
         JOIN invitations hi ON hi.event_id = r.event_id AND hi.guest_id = ? AND hi.host \
         ORDER BY r.created_at DESC, r.id DESC LIMIT ?"
    ))?;
    let rows = stmt.query_map(params![host_id, limit as i64], |r| {
        Ok((invite_request_from_row(r)?, r.get(8)?))
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// The kinds of email the site sends about parties, each with its own
/// switch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmailKind {
    /// "You're invited" (on unless turned off).
    Invites,
    /// A host's announcement (by email: as for changes, until they choose).
    Announcements,
    /// A new time or place, a cancellation, a restore (on unless turned off).
    Changes,
    /// The day before a party they said yes or maybe to (off unless on).
    Reminders,
    /// "The host invited the person you asked for" (off unless on).
    Requests,
    /// A reply in a comment thread they started or replied in (on unless
    /// turned off).
    Replies,
}

impl EmailKind {
    fn column(self) -> &'static str {
        match self {
            EmailKind::Invites => "coalesce(g.email_invites, true)",
            EmailKind::Announcements => "coalesce(g.email_announcements, g.email_changes, true)",
            EmailKind::Changes => "coalesce(g.email_changes, true)",
            EmailKind::Reminders => "coalesce(g.email_reminders, false)",
            EmailKind::Requests => "coalesce(g.email_requests, false)",
            EmailKind::Replies => "coalesce(g.email_replies, true)",
        }
    }

    /// SQL: guest `g` gets this kind by email (has an address, wants it).
    fn by_email(self) -> String {
        format!("(g.email IS NOT NULL AND {})", self.column())
    }

    /// SQL: guest `g` gets this kind in a browser (wants it, and has a
    /// browser that turned notifications on and is still signed in).
    fn by_push(self) -> String {
        let column = match self {
            EmailKind::Invites => "push_invites",
            EmailKind::Announcements => "push_announcements",
            EmailKind::Changes => "push_changes",
            EmailKind::Reminders => "push_reminders",
            EmailKind::Requests => "push_requests",
            EmailKind::Replies => "push_replies",
        };
        format!(
            "(coalesce(g.{column}, true) AND EXISTS (SELECT 1 FROM push_subscriptions ps \
             JOIN sessions s ON s.token = ps.session WHERE ps.guest_id = g.id))"
        )
    }
}

/// How often a guest gets a summary of new comments on their parties.
pub const DIGESTS: [&str; 3] = ["off", "daily", "weekly"];

/// A guest's email choices.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EmailPrefs {
    pub invites: bool,
    pub announcements: bool,
    pub changes: bool,
    pub reminders: bool,
    pub requests: bool,
    pub replies: bool,
    /// One of `DIGESTS`.
    pub digest: String,
}

pub fn email_prefs(c: &Connection, guest_id: i64) -> anyhow::Result<EmailPrefs> {
    Ok(c
        .query_row(
            "SELECT coalesce(g.email_invites, true), coalesce(g.email_changes, true), \
                    coalesce(g.email_reminders, false), coalesce(g.email_requests, false), \
                    coalesce(g.comment_digest, 'off'), coalesce(g.email_replies, true), \
                    coalesce(g.email_announcements, g.email_changes, true) FROM guests g WHERE g.id = ?",
            [guest_id],
            |r| {
                Ok(EmailPrefs {
                    invites: r.get(0)?,
                    changes: r.get(1)?,
                    reminders: r.get(2)?,
                    requests: r.get(3)?,
                    digest: r.get(4)?,
                    replies: r.get(5)?,
                    announcements: r.get(6)?,
                })
            },
        )
        .optional()?
        .unwrap_or(EmailPrefs {
            invites: false,
            announcements: false,
            changes: false,
            reminders: false,
            requests: false,
            replies: false,
            digest: "off".into(),
        }))
}

pub fn set_email_prefs(c: &Connection, guest_id: i64, p: &EmailPrefs) -> anyhow::Result<()> {
    let digest = if DIGESTS.contains(&p.digest.as_str()) {
        p.digest.as_str()
    } else {
        "off"
    };
    c.execute(
        "UPDATE guests SET email_invites = ?, email_changes = ?, email_reminders = ?, email_requests = ?, \
         email_replies = ?, email_announcements = ?, \
         digest_sent_at = CASE WHEN coalesce(comment_digest, 'off') = ? THEN digest_sent_at END, \
         comment_digest = ? WHERE id = ?",
        params![
            p.invites,
            p.changes,
            p.reminders,
            p.requests,
            p.replies,
            p.announcements,
            digest,
            digest,
            guest_id
        ],
    )?;
    Ok(())
}

/// A guest's browser-notification choices, by kind (for every browser
/// they turned notifications on in).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PushPrefs {
    pub invites: bool,
    pub announcements: bool,
    pub changes: bool,
    pub reminders: bool,
    pub requests: bool,
    pub replies: bool,
}

pub fn push_prefs(c: &Connection, guest_id: i64) -> anyhow::Result<PushPrefs> {
    Ok(c.query_row(
        "SELECT coalesce(push_invites, true), coalesce(push_announcements, true), \
                    coalesce(push_changes, true), coalesce(push_reminders, true), \
                    coalesce(push_requests, true), coalesce(push_replies, true) \
             FROM guests WHERE id = ?",
        [guest_id],
        |r| {
            Ok(PushPrefs {
                invites: r.get(0)?,
                announcements: r.get(1)?,
                changes: r.get(2)?,
                reminders: r.get(3)?,
                requests: r.get(4)?,
                replies: r.get(5)?,
            })
        },
    )
    .optional()?
    .unwrap_or(PushPrefs {
        invites: false,
        announcements: false,
        changes: false,
        reminders: false,
        requests: false,
        replies: false,
    }))
}

pub fn set_push_prefs(c: &Connection, guest_id: i64, p: &PushPrefs) -> anyhow::Result<()> {
    c.execute(
        "UPDATE guests SET push_invites = ?, push_announcements = ?, push_changes = ?, \
         push_reminders = ?, push_requests = ?, push_replies = ? WHERE id = ?",
        params![
            p.invites,
            p.announcements,
            p.changes,
            p.reminders,
            p.requests,
            p.replies,
            guest_id
        ],
    )?;
    Ok(())
}

/// Saves a browser's push subscription for the guest signed in there with
/// `session`. The same browser subscribing again (or for someone else, on
/// a shared computer) replaces what it had. Also clears out subscriptions
/// of browsers that have since signed out.
pub fn save_push_subscription(
    c: &Connection,
    guest_id: i64,
    session: &str,
    sub: &crate::push::Subscription,
    now: Timestamp,
) -> anyhow::Result<()> {
    c.execute(
        "DELETE FROM push_subscriptions WHERE session NOT IN (SELECT token FROM sessions)",
        [],
    )?;
    c.execute(
        "INSERT OR REPLACE INTO push_subscriptions (endpoint, guest_id, session, p256dh, auth, created_at) \
         VALUES (?, ?, ?, ?, ?, CAST(? AS TIMESTAMP))",
        params![
            sub.endpoint,
            guest_id,
            session,
            sub.p256dh,
            sub.auth,
            utc_civil(now).to_string()
        ],
    )?;
    Ok(())
}

/// Forgets a subscription: the browser turned notifications off, or its
/// push service says it's gone. `guest_id` None: whoever's it was.
pub fn delete_push_subscription(
    c: &Connection,
    endpoint: &str,
    guest_id: Option<i64>,
) -> anyhow::Result<()> {
    c.execute(
        "DELETE FROM push_subscriptions WHERE endpoint = ? AND (? IS NULL OR guest_id = ?)",
        params![endpoint, guest_id, guest_id],
    )?;
    Ok(())
}

/// Forgets whatever subscription the browser signed in with `session`
/// had: it found it has none (its notifications were blocked or reset in
/// the browser's settings), so whatever the site kept for it is dead.
pub fn delete_session_push_subscriptions(c: &Connection, session: &str) -> anyhow::Result<()> {
    c.execute(
        "DELETE FROM push_subscriptions WHERE session = ?",
        [session],
    )?;
    Ok(())
}

/// Forgets every browser's subscription (after a new site key: see
/// `AppState::new_push_key`). Returns how many there were.
pub fn delete_all_push_subscriptions(c: &Connection) -> anyhow::Result<usize> {
    Ok(c.execute("DELETE FROM push_subscriptions", [])?)
}

/// Browsers with notifications on (still signed in), and how many guests
/// they belong to.
pub fn push_totals(c: &Connection) -> anyhow::Result<(i64, i64)> {
    Ok(c.query_row(
        "SELECT count(*), count(DISTINCT ps.guest_id) FROM push_subscriptions ps \
         JOIN sessions s ON s.token = ps.session",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?)
}

/// How many browsers the guest has notifications on in (still signed in).
pub fn push_browsers(c: &Connection, guest_id: i64) -> anyhow::Result<i64> {
    Ok(c.query_row(
        "SELECT count(*) FROM push_subscriptions ps JOIN sessions s ON s.token = ps.session \
         WHERE ps.guest_id = ?",
        [guest_id],
        |r| r.get(0),
    )?)
}

/// The browsers to notify for each of these guests (signed in ones only).
pub fn push_subscriptions(
    c: &Connection,
    guest_ids: &[i64],
) -> anyhow::Result<Vec<(i64, crate::push::Subscription)>> {
    if guest_ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut stmt = c.prepare(
        "SELECT ps.guest_id, ps.endpoint, ps.p256dh, ps.auth FROM push_subscriptions ps \
         JOIN sessions s ON s.token = ps.session ORDER BY ps.guest_id, ps.created_at",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            crate::push::Subscription {
                endpoint: r.get(1)?,
                p256dh: r.get(2)?,
                auth: r.get(3)?,
            },
        ))
    })?;
    let all: Vec<_> = rows.collect::<Result<_, _>>()?;
    Ok(all
        .into_iter()
        .filter(|(g, _)| guest_ids.contains(g))
        .collect())
}

/// A comment for someone's digest.
#[derive(Debug, Clone)]
pub struct DigestComment {
    pub event_id: i64,
    pub event_title: String,
    pub author: String,
    pub content: String,
    pub private: bool,
}

/// Digests due now (local time `now` in `tz`): daily ones once a day from
/// 8am, weekly ones every seven days from 8am (the first on a Monday). Each
/// due guest is marked sent; those with new comments on their parties since
/// their last digest come back with them (comments they can see, not their
/// own). The first digest covers the last day or week.
pub fn take_due_digests(
    c: &mut Connection,
    now_utc: Timestamp,
    tz: &TimeZone,
) -> anyhow::Result<Vec<(Guest, &'static str, Vec<DigestComment>)>> {
    let now = now_utc.to_zoned_datetime(tz.clone());
    if now.hour() < 8 {
        return Ok(Vec::new());
    }
    let t = c.transaction()?;
    let rows: Vec<(i64, String, Option<String>)> = {
        let mut stmt = t.prepare(&format!(
            "SELECT id, comment_digest, strftime(digest_sent_at, {SQL_ISO}) FROM guests \
             WHERE coalesce(comment_digest, 'off') IN ('daily', 'weekly') AND email IS NOT NULL"
        ))?;
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<Result<_, _>>()?
    };
    let today = now.date();
    let mut out = Vec::new();
    for (guest_id, kind, sent) in rows {
        let sent = sent
            .and_then(|s| s.parse::<DateTime>().ok())
            .and_then(|d| d.to_zoned_datetime(TimeZone::UTC).ok())
            .map(|z| z.timestamp());
        let sent_day = sent.map(|s| s.to_zoned_datetime(tz.clone()).date());
        let (due, period, span) = match kind.as_str() {
            "daily" => (sent_day.is_none_or(|d| d < today), "daily", 1),
            _ => (
                match sent_day {
                    None => now.weekday() == jiff::civil::Weekday::Monday,
                    Some(d) => today.since(d).map(|s| s.get_days() >= 7).unwrap_or(false),
                },
                "weekly",
                7,
            ),
        };
        if !due {
            continue;
        }
        let since =
            sent.unwrap_or(now_utc.checked_sub(jiff::SignedDuration::from_hours(24 * span))?);
        t.execute(
            "UPDATE guests SET digest_sent_at = CAST(? AS TIMESTAMP) WHERE id = ?",
            params![utc_civil(now_utc).to_string(), guest_id],
        )?;
        let comments: Vec<DigestComment> = {
            let mut stmt = t.prepare(
                "SELECT e.id, e.title, a.name, cm.content, cm.private \
                 FROM comments cm JOIN events e ON e.id = cm.event_id JOIN guests a ON a.id = cm.guest_id \
                 JOIN invitations i ON i.event_id = cm.event_id AND i.guest_id = ? \
                 WHERE cm.created_at > CAST(? AS TIMESTAMP) AND cm.guest_id <> ? AND cm.deleted_at IS NULL \
                   AND (NOT cm.private OR coalesce(i.host, false) \
                        OR EXISTS (SELECT 1 FROM comments root WHERE root.id = cm.parent_id AND root.guest_id = i.guest_id)) \
                 ORDER BY e.starts_at, e.id, cm.created_at, cm.id",
            )?;
            stmt.query_map(
                params![guest_id, utc_civil(since).to_string(), guest_id],
                |r| {
                    Ok(DigestComment {
                        event_id: r.get(0)?,
                        event_title: r.get(1)?,
                        author: r.get(2)?,
                        content: r.get(3)?,
                        private: r.get(4)?,
                    })
                },
            )?
            .collect::<Result<_, _>>()?
        };
        if !comments.is_empty()
            && let Some(guest) = get_guest(&t, guest_id)?
        {
            out.push((guest, period, comments));
        }
    }
    t.commit()?;
    Ok(out)
}

/// Someone to email about an event: they have an address and haven't
/// turned email off.
#[derive(Debug, Clone)]
pub struct Recipient {
    pub guest: Guest,
    pub response: Option<String>,
    pub is_host: bool,
    /// Wants this kind by email (and has an address).
    pub by_email: bool,
    /// Wants this kind in a browser (and has one signed in with it on).
    pub by_push: bool,
}

/// Everyone invited to the event who wants this kind of notification, by
/// email or in a browser, or just `only` of them.
pub fn recipients(
    c: &Connection,
    event_id: i64,
    only: Option<&[i64]>,
    kind: EmailKind,
) -> anyhow::Result<Vec<Recipient>> {
    let mut stmt = c.prepare(&format!(
        "SELECT {GUEST_COLS_G}, i.response, coalesce(i.host, false), {email}, {push} \
         FROM invitations i JOIN guests g ON g.id = i.guest_id \
         WHERE i.event_id = ? AND ({email} OR {push}) \
         ORDER BY g.id",
        email = kind.by_email(),
        push = kind.by_push(),
    ))?;
    let rows = stmt.query_map([event_id], |r| {
        Ok(Recipient {
            guest: guest_from_row(r)?,
            response: r.get(GUEST_COL_COUNT)?,
            is_host: r.get(GUEST_COL_COUNT + 1)?,
            by_email: r.get(GUEST_COL_COUNT + 2)?,
            by_push: r.get(GUEST_COL_COUNT + 3)?,
        })
    })?;
    let all: Vec<Recipient> = rows.collect::<Result<_, _>>()?;
    Ok(match only {
        Some(ids) => all
            .into_iter()
            .filter(|r| ids.contains(&r.guest.id))
            .collect(),
        None => all,
    })
}

/// Who to tell about a new reply `reply_id`: everyone else in its thread
/// (whoever started it, and whoever has replied) who is still invited and
/// wants replies, by email or in a browser. A private thread only ever
/// reaches its starter and hosts. Also returns the thread's first comment.
pub fn reply_recipients(
    c: &Connection,
    reply_id: i64,
) -> anyhow::Result<Option<(Comment, Vec<Recipient>)>> {
    let root: Option<Comment> = c
        .query_row(
            &format!(
                "{} WHERE c.id = (SELECT parent_id FROM comments WHERE id = ?)",
                comment_select()
            ),
            [reply_id],
            comment_from_row,
        )
        .optional()?;
    let Some(root) = root else { return Ok(None) };
    let mut stmt = c.prepare(&format!(
        "SELECT {GUEST_COLS_G}, i.response, coalesce(i.host, false), {email}, {push} FROM guests g \
         JOIN invitations i ON i.guest_id = g.id AND i.event_id = ? \
         WHERE g.id IN (SELECT guest_id FROM comments WHERE id = ? OR parent_id = ?) \
           AND g.id <> (SELECT guest_id FROM comments WHERE id = ?) \
           AND ({email} OR {push}) \
           AND (NOT ? OR g.id = ? OR coalesce(i.host, false)) \
           AND NOT EXISTS (SELECT 1 FROM reply_mails rm WHERE rm.guest_id = g.id AND rm.root_id = ? \
                AND rm.sent_at >= coalesce(i.seen_at, TIMESTAMP '1970-01-01')) \
         ORDER BY g.id",
        email = EmailKind::Replies.by_email(),
        push = EmailKind::Replies.by_push(),
    ))?;
    let rows = stmt.query_map(
        params![
            root.event_id,
            root.id,
            root.id,
            reply_id,
            root.private,
            root.guest_id,
            root.id
        ],
        |r| {
            Ok(Recipient {
                guest: guest_from_row(r)?,
                response: r.get(GUEST_COL_COUNT)?,
                is_host: r.get(GUEST_COL_COUNT + 1)?,
                by_email: r.get(GUEST_COL_COUNT + 2)?,
                by_push: r.get(GUEST_COL_COUNT + 3)?,
            })
        },
    )?;
    let guests = rows.collect::<Result<_, _>>()?;
    Ok(Some((root, guests)))
}

/// Notes that these guests were just emailed about a reply in thread
/// `root_id`: `reply_recipients` leaves them out until they next open the
/// party's page.
pub fn note_reply_mails(
    c: &Connection,
    root_id: i64,
    guest_ids: &[i64],
    now: Timestamp,
) -> anyhow::Result<()> {
    for id in guest_ids {
        c.execute(
            "INSERT OR REPLACE INTO reply_mails (guest_id, root_id, sent_at) VALUES (?, ?, CAST(? AS TIMESTAMP))",
            params![id, root_id, utc_civil(now).to_string()],
        )?;
    }
    Ok(())
}

/// The password of whoever has this email address, for signing in.
pub struct PasswordLogin {
    pub guest_id: i64,
    /// None: they haven't set one (or no such email).
    pub hash: Option<String>,
    /// Too many wrong tries lately: refuse even the right password.
    pub locked: bool,
}

pub fn password_login(
    c: &Connection,
    email: &str,
    now: Timestamp,
) -> anyhow::Result<Option<PasswordLogin>> {
    let email = email.trim();
    if email.is_empty() {
        return Ok(None);
    }
    let row: Option<(i64, Option<String>, i64, Option<String>)> = c
        .query_row(
            &format!(
                "SELECT id, password_hash, coalesce(password_failures, 0), strftime(password_failed_at, {SQL_ISO}) \
                 FROM guests WHERE lower(email) = lower(?)"
            ),
            [email],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    Ok(row.map(|(guest_id, hash, failures, failed_at)| {
        let failed_at = failed_at
            .and_then(|s| s.parse::<DateTime>().ok())
            .and_then(|d| d.to_zoned_datetime(TimeZone::UTC).ok())
            .map(|z| z.timestamp());
        let locked = failures >= crate::password::TRIES
            && failed_at.is_some_and(|at| now.duration_since(at) < crate::password::LOCK_FOR);
        PasswordLogin {
            guest_id,
            hash,
            locked,
        }
    }))
}

/// A wrong password for this guest; a lock that's run out starts over.
pub fn password_failed(c: &Connection, guest_id: i64, now: Timestamp) -> anyhow::Result<()> {
    let lock = crate::password::LOCK_FOR.as_secs();
    c.execute(
        &format!(
            "UPDATE guests SET password_failures = CASE \
                 WHEN password_failed_at IS NULL OR password_failed_at <= CAST(? AS TIMESTAMP) - INTERVAL {lock} SECOND THEN 1 \
                 ELSE coalesce(password_failures, 0) + 1 END, \
             password_failed_at = CAST(? AS TIMESTAMP) WHERE id = ?"
        ),
        params![utc_civil(now).to_string(), utc_civil(now).to_string(), guest_id],
    )?;
    Ok(())
}

/// Sets (Some: a hash from `password::hash`) or removes the guest's
/// password, and clears wrong tries.
pub fn set_password(c: &Connection, guest_id: i64, hash: Option<&str>) -> anyhow::Result<()> {
    c.execute(
        "UPDATE guests SET password_hash = ?, password_failures = 0, password_failed_at = NULL WHERE id = ?",
        params![hash, guest_id],
    )?;
    Ok(())
}

/// The right password: wrong tries start over.
pub fn password_worked(c: &Connection, guest_id: i64) -> anyhow::Result<()> {
    c.execute(
        "UPDATE guests SET password_failures = 0, password_failed_at = NULL WHERE id = ?",
        [guest_id],
    )?;
    Ok(())
}

pub fn has_password(c: &Connection, guest_id: i64) -> anyhow::Result<bool> {
    Ok(c.query_row(
        "SELECT password_hash IS NOT NULL FROM guests WHERE id = ?",
        [guest_id],
        |r| r.get(0),
    )
    .optional()?
    .unwrap_or(false))
}

/// How far ahead the day-before reminder goes out.
pub const REMINDER_AHEAD: jiff::SignedDuration = jiff::SignedDuration::from_hours(24);
/// No reminder for an invitation newer than this (its invitation email only
/// just went out), or for someone who answered within it. Hosts get none:
/// it's their party.
pub const REMINDER_QUIET: jiff::SignedDuration = jiff::SignedDuration::from_hours(12);

/// Reminders due at `now` (event time, in the site's zone; `now_utc` for
/// invitation times): guests who said yes or maybe to a party starting
/// within `REMINDER_AHEAD` that's still on. Marks them sent, so each goes
/// out once.
pub fn take_due_reminders(
    c: &mut Connection,
    now: DateTime,
    now_utc: Timestamp,
) -> anyhow::Result<Vec<(Recipient, Event)>> {
    let t = c.transaction()?;
    let until = now.checked_add(REMINDER_AHEAD)?;
    let quiet = utc_civil(now_utc.checked_sub(REMINDER_QUIET)?);
    let mut stmt = t.prepare(&format!(
        "SELECT {GUEST_COLS_G}, i.response, coalesce(i.host, false), e.id, {email}, {push} \
         FROM invitations i JOIN guests g ON g.id = i.guest_id JOIN events e ON e.id = i.event_id \
         WHERE i.response IN ('yes', 'maybe') AND i.reminded_at IS NULL AND e.cancelled_at IS NULL \
           AND NOT coalesce(i.host, false) \
           AND e.starts_at > CAST(? AS TIMESTAMP) AND e.starts_at <= CAST(? AS TIMESTAMP) \
           AND (i.invited_at IS NULL OR i.invited_at <= CAST(? AS TIMESTAMP)) \
           AND (i.responded_at IS NULL OR epoch_us(i.responded_at) <= ?) \
           AND ({email} OR {push}) \
         ORDER BY e.starts_at, g.id",
        email = EmailKind::Reminders.by_email(),
        push = EmailKind::Reminders.by_push(),
    ))?;
    // Someone who answered within the quiet time has the party in mind.
    let answered_before = now_utc.checked_sub(REMINDER_QUIET)?.as_microsecond();
    let rows = stmt.query_map(
        params![
            now.to_string(),
            until.to_string(),
            quiet.to_string(),
            answered_before
        ],
        |r| {
            Ok((
                Recipient {
                    guest: guest_from_row(r)?,
                    response: r.get(GUEST_COL_COUNT)?,
                    is_host: r.get(GUEST_COL_COUNT + 1)?,
                    by_email: r.get(GUEST_COL_COUNT + 3)?,
                    by_push: r.get(GUEST_COL_COUNT + 4)?,
                },
                r.get::<_, i64>(GUEST_COL_COUNT + 2)?,
            ))
        },
    )?;
    let due: Vec<(Recipient, i64)> = rows.collect::<Result<_, _>>()?;
    drop(stmt);
    let sent = utc_civil(now_utc).to_string();
    let mut out = Vec::with_capacity(due.len());
    for (recipient, event_id) in due {
        t.execute(
            "UPDATE invitations SET reminded_at = CAST(? AS TIMESTAMP) WHERE event_id = ? AND guest_id = ?",
            params![sent, event_id, recipient.guest.id],
        )?;
        if let Some(event) = get_event(&t, event_id)? {
            out.push((recipient, event));
        }
    }
    t.commit()?;
    Ok(out)
}

/// How long an emailed sign-in link works. Long enough for someone who
/// reads email once a day or two; each link still works only once.
pub const SIGN_IN_VALID: jiff::SignedDuration = jiff::SignedDuration::from_hours(72);
/// `SIGN_IN_VALID` in words, for pages and emails.
pub const SIGN_IN_VALID_TEXT: &str = "3 days";
/// Outstanding sign-in links kept per guest.
const SIGN_IN_KEEP: i64 = 5;
/// How often one guest can be sent one.
pub const SIGN_IN_EVERY: jiff::SignedDuration = jiff::SignedDuration::from_mins(2);

/// Someone asked for a sign-in link for `email`. If it's a guest's address
/// and they haven't had one in the last `SIGN_IN_EVERY`, returns them and a
/// fresh link token to email them (replacing any earlier link). Otherwise
/// None; callers answer the same either way, so the form doesn't say who's
/// on the site.
pub fn request_sign_in(c: &mut Connection, email: &str) -> anyhow::Result<Option<(Guest, String)>> {
    let email = email.trim();
    if email.is_empty() {
        return Ok(None);
    }
    let t = c.transaction()?;
    let row: Option<(i64, Option<String>)> = t
        .query_row(
            &format!(
                "SELECT id, strftime(sign_in_requested_at, {SQL_ISO}) FROM guests WHERE lower(email) = lower(?)"
            ),
            [email],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((guest_id, last)) = row else {
        return Ok(None);
    };
    let now = crate::clock::now();
    if let Some(last) = last
        .and_then(|l| l.parse::<DateTime>().ok())
        .and_then(|d| d.to_zoned_datetime(TimeZone::UTC).ok())
        && now.duration_since(last.timestamp()) < SIGN_IN_EVERY
    {
        return Ok(None);
    }
    let now_utc = utc_civil(now).to_string();
    let token = new_token();
    t.execute(
        "UPDATE guests SET sign_in_requested_at = CAST(? AS TIMESTAMP) WHERE id = ?",
        params![now_utc, guest_id],
    )?;
    // Keep the few most recent: each email they asked for should work.
    t.execute(
        "DELETE FROM sign_in_links WHERE guest_id = ? AND (created_at <= CAST(? AS TIMESTAMP) OR token NOT IN \
         (SELECT token FROM sign_in_links WHERE guest_id = ? ORDER BY created_at DESC LIMIT ?))",
        params![guest_id, utc_civil(now.checked_sub(SIGN_IN_VALID)?).to_string(), guest_id, SIGN_IN_KEEP - 1],
    )?;
    t.execute(
        "INSERT INTO sign_in_links (token, guest_id, created_at) VALUES (?, ?, CAST(? AS TIMESTAMP))",
        params![token, guest_id, now_utc],
    )?;
    let guest = get_guest(&t, guest_id)?.expect("found above");
    t.commit()?;
    Ok(Some((guest, token)))
}

/// The guest a sign-in link is for, if it still works.
pub fn sign_in_link(c: &Connection, token: &str) -> anyhow::Result<Option<Guest>> {
    let cutoff = utc_civil(crate::clock::now().checked_sub(SIGN_IN_VALID)?).to_string();
    let guest_id: Option<i64> = c
        .query_row(
            "SELECT guest_id FROM sign_in_links WHERE token = ? AND created_at > CAST(? AS TIMESTAMP)",
            params![token, cutoff],
            |r| r.get(0),
        )
        .optional()?;
    match guest_id {
        Some(id) => get_guest(c, id),
        None => Ok(None),
    }
}

/// Uses up a sign-in link: the guest it's for, if it still worked, and
/// whether this claimed their first link. A guest who never opened that link
/// gets a fresh private one, as opening it would have done (`claim_link`).
pub fn use_sign_in_link(c: &mut Connection, token: &str) -> anyhow::Result<Option<(Guest, bool)>> {
    let t = c.transaction()?;
    let Some(guest) = sign_in_link(&t, token)? else {
        return Ok(None);
    };
    t.execute("DELETE FROM sign_in_links WHERE guest_id = ?", [guest.id])?;
    t.commit()?;
    if guest.needs_claim() {
        if let Some(claimed) = claim_link(c, guest.id)? {
            return Ok(Some((claimed, true)));
        }
        // Claimed a moment ago by another request: use the new token.
        return Ok(get_guest(c, guest.id)?.map(|g| (g, false)));
    }
    Ok(Some((guest, false)))
}

/// What `merge_guests` did (or, for a dry run, would do).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MergeSummary {
    /// The guest who remains, as they are after the merge.
    pub kept: Guest,
    /// The guest who's gone; their link stops working.
    pub removed: Guest,
    /// Invitations moved over to the kept guest.
    pub invitations_moved: usize,
    /// Events both were invited to, now one invitation (host if either
    /// was, the kept guest's RSVP, or the other's if the kept one had none).
    pub invitations_combined: usize,
    pub comments_moved: usize,
    /// Events the removed guest created on the site.
    pub events_moved: usize,
    /// Guests the removed guest added on the site, and invitations they sent.
    pub guests_added_moved: usize,
    pub invites_sent_moved: usize,
    pub default_host_moved: bool,
    /// The kept guest had no email, so they took the removed guest's.
    pub email_moved: bool,
}

pub enum MergeGuests {
    Merged(Box<MergeSummary>),
    NotFound(i64),
    SameGuest,
}

/// Folds `other` into `keep`: everything `other` was invited to, said,
/// created or added becomes `keep`'s, then `other` is deleted (so their link
/// stops working). `keep` keeps their own name, link and, if they have one,
/// email. With `dry_run` nothing changes; the summary says what would.
pub fn merge_guests(
    c: &mut Connection,
    keep: i64,
    other: i64,
    dry_run: bool,
) -> anyhow::Result<MergeGuests> {
    if keep == other {
        return Ok(MergeGuests::SameGuest);
    }
    let t = c.transaction()?;
    let Some(kept) = get_guest(&t, keep)? else {
        return Ok(MergeGuests::NotFound(keep));
    };
    let Some(removed) = get_guest(&t, other)? else {
        return Ok(MergeGuests::NotFound(other));
    };

    // Events both are invited to: fold the other's invitation into keep's.
    let invitations_combined = t.execute(
        "UPDATE invitations AS k SET
             host = coalesce(k.host, false) OR coalesce(o.host, false),
             response = coalesce(k.response, o.response),
             responded_at = CASE WHEN k.response IS NULL THEN o.responded_at ELSE k.responded_at END,
             invited_at = least(coalesce(k.invited_at, o.invited_at), coalesce(o.invited_at, k.invited_at)),
             invited_by = coalesce(k.invited_by, o.invited_by)
         FROM invitations AS o
         WHERE k.guest_id = ? AND o.guest_id = ? AND k.event_id = o.event_id",
        params![keep, other],
    )?;
    t.execute(
        "DELETE FROM invitations WHERE guest_id = ? AND event_id IN (SELECT event_id FROM invitations WHERE guest_id = ?)",
        params![other, keep],
    )?;
    let invitations_moved = t.execute(
        "UPDATE invitations SET guest_id = ? WHERE guest_id = ?",
        params![keep, other],
    )?;
    let invites_sent_moved = t.execute(
        "UPDATE invitations SET invited_by = ? WHERE invited_by = ?",
        params![keep, other],
    )?;
    let comments_moved = t.execute(
        "UPDATE comments SET guest_id = ? WHERE guest_id = ?",
        params![keep, other],
    )?;
    let events_moved = t.execute(
        "UPDATE events SET created_by = ? WHERE created_by = ?",
        params![keep, other],
    )?;
    let guests_added_moved = t.execute(
        "UPDATE guests SET added_by = ? WHERE added_by = ?",
        params![keep, other],
    )?;
    let default_host_moved = t.execute(
        "UPDATE settings SET value = ? WHERE key = ? AND value = ?",
        params![keep.to_string(), DEFAULT_HOST_KEY, other.to_string()],
    )? > 0;
    if removed.can_create_events {
        t.execute(
            "UPDATE guests SET can_create_events = true WHERE id = ?",
            [keep],
        )?;
    }
    t.execute("DELETE FROM email_changes WHERE guest_id = ?", [other])?;
    // Browsers signed in as either stay signed in, as the kept guest.
    t.execute(
        "UPDATE sessions SET guest_id = ? WHERE guest_id = ?",
        params![keep, other],
    )?;
    t.execute(
        "UPDATE passkeys SET guest_id = ? WHERE guest_id = ?",
        params![keep, other],
    )?;
    t.execute(
        "UPDATE invite_requests SET requested_by = ? WHERE requested_by = ?",
        params![keep, other],
    )?;
    t.execute("DELETE FROM sign_in_links WHERE guest_id = ?", [other])?;
    t.execute("DELETE FROM guests WHERE id = ?", [other])?;
    let email_moved = kept.email.is_none() && removed.email.is_some();
    if email_moved {
        t.execute(
            "UPDATE guests SET email = ? WHERE id = ?",
            params![removed.email, keep],
        )?;
    }
    let kept = get_guest(&t, keep)?.expect("not deleted");
    if dry_run {
        t.rollback()?;
    } else {
        t.commit()?;
    }
    Ok(MergeGuests::Merged(Box::new(MergeSummary {
        kept,
        removed,
        invitations_moved,
        invitations_combined,
        comments_moved,
        events_moved,
        guests_added_moved,
        invites_sent_moved,
        default_host_moved,
        email_moved,
    })))
}

/// The admin replacing a guest's link (which starts its expiry afresh),
/// with `feed` their feed/calendar address too, and unless `keep_sessions`
/// signing out every browser they're signed in on.
pub fn rotate_token(
    c: &mut Connection,
    guest_id: i64,
    feed: bool,
    keep_sessions: bool,
) -> anyhow::Result<Option<Guest>> {
    let (feed_token, calendar_token) = if feed {
        (Some(new_token()), Some(new_token()))
    } else {
        (None, None)
    };
    let t = c.transaction()?;
    let guest = t
        .query_row(
            &format!(
                "UPDATE guests SET token = ?, feed_token = coalesce(?, feed_token), \
                 calendar_token = coalesce(?, calendar_token), token_issued_at = CAST(? AS TIMESTAMP) WHERE id = ? RETURNING {GUEST_COLS}"
            ),
            params![new_token(), feed_token, calendar_token, utc_civil(crate::clock::now()).to_string(), guest_id],
            guest_from_row,
        )
        .optional()?;
    if guest.is_some() && !keep_sessions {
        t.execute("DELETE FROM sessions WHERE guest_id = ?", [guest_id])?;
        t.execute("DELETE FROM passkeys WHERE guest_id = ?", [guest_id])?;
    }
    t.commit()?;
    Ok(guest)
}

/// How long a signed-in browser stays signed in without being used.
pub const SESSION_IDLE: jiff::SignedDuration = jiff::SignedDuration::from_hours(180 * 24);
/// A session's last use is recorded at most this often.
const SESSION_TOUCH: jiff::SignedDuration = jiff::SignedDuration::from_hours(24);

/// Signs a browser in: a new session token for its cookie.
pub fn create_session(c: &Connection, guest_id: i64) -> anyhow::Result<String> {
    let token = new_token();
    let now = utc_civil(crate::clock::now()).to_string();
    c.execute(
        "INSERT INTO sessions (token, guest_id, created_at, last_used_at) VALUES (?, ?, CAST(? AS TIMESTAMP), CAST(? AS TIMESTAMP))",
        params![token, guest_id, now, now],
    )?;
    Ok(token)
}

/// The guest a browser's session belongs to, if it's still good. Notes the
/// use (at most daily), which keeps it going.
pub fn guest_by_session(c: &mut Connection, token: &str) -> anyhow::Result<Option<Guest>> {
    let now = crate::clock::now();
    let idle_cutoff = utc_civil(now.checked_sub(SESSION_IDLE)?).to_string();
    let row: Option<(i64, bool)> = c
        .query_row(
            "SELECT guest_id, last_used_at < CAST(? AS TIMESTAMP) FROM sessions \
             WHERE token = ? AND last_used_at > CAST(? AS TIMESTAMP)",
            params![
                utc_civil(now.checked_sub(SESSION_TOUCH)?).to_string(),
                token,
                idle_cutoff
            ],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((guest_id, stale)) = row else {
        return Ok(None);
    };
    if stale {
        c.execute(
            "UPDATE sessions SET last_used_at = CAST(? AS TIMESTAMP) WHERE token = ?",
            params![utc_civil(now).to_string(), token],
        )?;
    }
    get_guest(c, guest_id)
}

/// Signs one browser out.
pub fn end_session(c: &Connection, token: &str) -> anyhow::Result<()> {
    c.execute("DELETE FROM sessions WHERE token = ?", [token])?;
    Ok(())
}

/// Whether the guest's link still signs people in: always with
/// `link_days` None, else for that many days after it was issued.
pub fn link_works(c: &Connection, guest_id: i64, link_days: Option<u32>) -> anyhow::Result<bool> {
    Ok(link_expires(c, guest_id, link_days)?.is_none_or(|at| crate::clock::now() < at))
}

/// When the guest's link stops working if it isn't used before then: that
/// many days after it last signed a browser in, or after it was issued.
pub fn link_expires(
    c: &Connection,
    guest_id: i64,
    link_days: Option<u32>,
) -> anyhow::Result<Option<Timestamp>> {
    let Some(days) = link_days else {
        return Ok(None);
    };
    let issued: Option<String> = c
        .query_row(
            &format!(
                "SELECT strftime(greatest(token_issued_at, coalesce(token_used_at, token_issued_at)), {SQL_ISO}) \
                 FROM guests WHERE id = ?"
            ),
            [guest_id],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    // No issue time (a row added outside the app): treat it as just issued.
    let issued = issued
        .and_then(|i| i.parse::<DateTime>().ok())
        .and_then(|d| d.to_zoned_datetime(TimeZone::UTC).ok())
        .map(|z| z.timestamp())
        .unwrap_or_else(crate::clock::now);
    Ok(Some(issued.checked_add(
        jiff::SignedDuration::from_hours(i64::from(days) * 24),
    )?))
}

/// Notes that the guest's private link just signed a browser in, which
/// keeps it working another `link_days`.
pub fn link_used(c: &Connection, guest_id: i64) -> anyhow::Result<()> {
    c.execute(
        "UPDATE guests SET token_used_at = CAST(? AS TIMESTAMP) WHERE id = ?",
        params![utc_civil(crate::clock::now()).to_string(), guest_id],
    )?;
    Ok(())
}

/// A browser from before sessions existed has the guest's link in its
/// cookie. While that link still works, swaps it for a session (the new
/// cookie value); otherwise None. A real session's token is left alone.
pub fn upgrade_legacy_cookie(
    c: &mut Connection,
    value: &str,
    link_days: Option<u32>,
) -> anyhow::Result<Option<String>> {
    let is_session: bool = c.query_row(
        "SELECT count(*) > 0 FROM sessions WHERE token = ?",
        [value],
        |r| r.get(0),
    )?;
    if is_session {
        return Ok(None);
    }
    let Some(guest) = guest_by_token(c, value)? else {
        return Ok(None);
    };
    if guest.needs_claim() || !link_works(c, guest.id, link_days)? {
        return Ok(None);
    }
    link_used(c, guest.id)?;
    Ok(Some(create_session(c, guest.id)?))
}

// ---- edits, cancellations and their history ---------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeKind {
    Edited,
    Cancelled,
    Restored,
}

impl ChangeKind {
    fn as_str(self) -> &'static str {
        match self {
            ChangeKind::Edited => "edited",
            ChangeKind::Cancelled => "cancelled",
            ChangeKind::Restored => "restored",
        }
    }
}

/// The old values of whatever an edit changed (`None`: unchanged).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ChangedFrom {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub starts_at: Option<DateTime>,
    /// The end changed; `ends_at` is the old end (possibly none).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ends_changed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ends_at: Option<DateTime>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub description_changed: bool,
}

impl ChangedFrom {
    /// The time or place changed: worth a banner, since guests may need to
    /// change their plans (or their RSVP).
    pub fn moved(&self) -> bool {
        self.starts_at.is_some() || self.ends_changed || self.location.is_some()
    }

    pub fn is_empty(&self) -> bool {
        *self == ChangedFrom::default()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventChange {
    pub id: i64,
    pub event_id: i64,
    pub changed_at: Timestamp,
    pub kind: ChangeKind,
    pub before: ChangedFrom,
    /// The admin's explanation, shown to guests ("Rain! See you next week").
    pub note: String,
}

fn record_change(
    c: &Connection,
    event_id: i64,
    kind: ChangeKind,
    before: &ChangedFrom,
    note: &str,
) -> anyhow::Result<EventChange> {
    let changed_at = crate::clock::now();
    let id: i64 = c.query_row(
        "INSERT INTO event_changes (event_id, changed_at, kind, before, note) \
         VALUES (?, CAST(? AS TIMESTAMP), ?, ?, ?) RETURNING id",
        params![
            event_id,
            utc_civil(changed_at).to_string(),
            kind.as_str(),
            serde_json::to_string(before)?,
            note
        ],
        |r| r.get(0),
    )?;
    Ok(EventChange {
        id,
        event_id,
        changed_at,
        kind,
        before: before.clone(),
        note: note.to_string(),
    })
}

/// How long after the last edit its email waits, in case another follows.
pub const CHANGE_MAIL_WAIT: jiff::SignedDuration = jiff::SignedDuration::from_mins(10);

/// Queues the email for an edit to `event_id` by `actor`: due
/// `CHANGE_MAIL_WAIT` from now, pushed back by each further edit, which
/// joins the same email. A different actor's edits share it too (the email
/// skips the latest actor).
pub fn queue_change_mail(
    c: &Connection,
    change: &EventChange,
    actor: Option<i64>,
) -> anyhow::Result<()> {
    let due = utc_civil(crate::clock::now().checked_add(CHANGE_MAIL_WAIT)?).to_string();
    c.execute(
        "INSERT INTO change_mail (event_id, first_change_id, actor, due_at) VALUES (?, ?, ?, CAST(? AS TIMESTAMP)) \
         ON CONFLICT (event_id) DO UPDATE SET actor = excluded.actor, due_at = excluded.due_at",
        params![change.event_id, change.id, actor, due],
    )?;
    Ok(())
}

/// Drops an event's waiting edit email: it was cancelled, which gets an
/// email of its own, and the edits no longer matter.
pub fn drop_change_mail(c: &Connection, event_id: i64) -> anyhow::Result<()> {
    c.execute("DELETE FROM change_mail WHERE event_id = ?", [event_id])?;
    Ok(())
}

/// Edit emails whose wait is over, taken off the queue: each event's edits
/// since the first queued one, merged into one change (old values from
/// before the first edit, dropping anything that ended up back where it
/// was), with the actor to skip. Events whose edits cancel out are skipped.
pub fn take_due_change_mail(
    c: &mut Connection,
) -> anyhow::Result<Vec<(EventChange, Event, Option<i64>)>> {
    let t = c.transaction()?;
    let now = utc_civil(crate::clock::now()).to_string();
    let due: Vec<(i64, i64, Option<i64>)> = {
        let mut stmt = t.prepare(
            "SELECT event_id, first_change_id, actor FROM change_mail WHERE due_at <= CAST(? AS TIMESTAMP) ORDER BY due_at",
        )?;
        stmt.query_map([&now], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<Result<_, _>>()?
    };
    let mut out = Vec::new();
    for (event_id, first, actor) in due {
        t.execute("DELETE FROM change_mail WHERE event_id = ?", [event_id])?;
        let Some(event) = get_event(&t, event_id)? else {
            continue;
        };
        if event.cancelled {
            continue;
        }
        let edits: Vec<EventChange> = {
            let mut stmt = t.prepare(&format!(
                "SELECT {CHANGE_COLS} FROM event_changes ch WHERE ch.event_id = ? AND ch.id >= ? AND ch.kind = 'edited' \
                 ORDER BY ch.changed_at, ch.id"
            ))?;
            stmt.query_map(params![event_id, first], change_from_row)?
                .collect::<Result<_, _>>()?
        };
        let Some(last) = edits.last().cloned() else {
            continue;
        };
        let merged = merge_edits(&edits, &event);
        if merged.moved() {
            out.push((
                EventChange {
                    before: merged,
                    ..last
                },
                event,
                actor,
            ));
        }
    }
    t.commit()?;
    Ok(out)
}

/// Several edits in a row as one: each field's value from before the first
/// edit that touched it, left out if it's back where it started.
fn merge_edits(edits: &[EventChange], now: &Event) -> ChangedFrom {
    let mut m = ChangedFrom::default();
    for e in edits {
        let b = &e.before;
        if m.title.is_none() {
            m.title = b.title.clone();
        }
        if m.starts_at.is_none() {
            m.starts_at = b.starts_at;
        }
        if !m.ends_changed && b.ends_changed {
            m.ends_changed = true;
            m.ends_at = b.ends_at;
        }
        if m.location.is_none() {
            m.location = b.location.clone();
        }
        m.description_changed |= b.description_changed;
    }
    if m.title.as_deref() == Some(now.title.as_str()) {
        m.title = None;
    }
    if m.starts_at == Some(now.starts_at) {
        m.starts_at = None;
    }
    if m.ends_changed && m.ends_at == now.ends_at {
        m.ends_changed = false;
        m.ends_at = None;
    }
    if m.location.as_deref() == Some(now.location.as_str()) {
        m.location = None;
    }
    m
}

/// What `edit_event` may change; `None` leaves a field alone.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EventEdit {
    pub title: Option<String>,
    pub starts_at: Option<DateTime>,
    pub ends_at: Option<DateTime>,
    /// Remove the end time (the event then counts as over once it starts).
    #[serde(default)]
    pub clear_ends: bool,
    pub location: Option<String>,
    pub description: Option<String>,
    /// How many people each guest may bring. Lowering it keeps RSVPs that
    /// already bring more (hosts see them as over).
    #[serde(default)]
    pub plus_one_limit: Option<i64>,
    /// When the host would like answers by; `clear_rsvp_by` removes it.
    #[serde(default)]
    pub rsvp_by: Option<DateTime>,
    #[serde(default)]
    pub clear_rsvp_by: bool,
    #[serde(default)]
    pub note: String,
}

// Returned once per edit, so the size of `Edited` doesn't matter.
#[allow(clippy::large_enum_variant)]
pub enum EditOutcome {
    /// The event as it is now, and the change (`None` if nothing differed).
    Edited(Event, Option<EventChange>),
    NoSuchEvent,
    Invalid(String),
}

/// Changes an event's details in place. RSVPs and comments are kept; a
/// change of time or place is recorded so guests see a banner and a feed
/// entry.
pub fn edit_event(
    c: &mut Connection,
    event_id: i64,
    edit: &EventEdit,
) -> anyhow::Result<EditOutcome> {
    let t = c.transaction()?;
    let Some(old) = get_event(&t, event_id)? else {
        return Ok(EditOutcome::NoSuchEvent);
    };
    let mut before = ChangedFrom::default();
    let title = edit.title.clone().unwrap_or_else(|| old.title.clone());
    if title.trim().is_empty() {
        return Ok(EditOutcome::Invalid("the title can't be empty".into()));
    }
    if title != old.title {
        before.title = Some(old.title.clone());
    }
    let starts_at = edit.starts_at.unwrap_or(old.starts_at);
    if starts_at != old.starts_at {
        before.starts_at = Some(old.starts_at);
    }
    let end_edit = if edit.clear_ends {
        Some(None)
    } else {
        edit.ends_at.map(Some)
    };
    let ends_at = match end_edit {
        Some(new_end) => new_end,
        // Moving the start drags an existing end along with it, keeping
        // the party's length, unless a new end was given too.
        None => old.ends_at.map(|end| match old.starts_at.until(starts_at) {
            Ok(shift) => end.checked_add(shift).unwrap_or(end),
            Err(_) => end,
        }),
    };
    if ends_at != old.ends_at {
        before.ends_changed = true;
        before.ends_at = old.ends_at;
    }
    if let Some(end) = ends_at
        && end <= starts_at
    {
        return Ok(EditOutcome::Invalid(format!(
            "the end ({end}) must be after the start ({starts_at})"
        )));
    }
    let location = edit
        .location
        .clone()
        .unwrap_or_else(|| old.location.clone());
    if location != old.location {
        before.location = Some(old.location.clone());
    }
    let description = edit
        .description
        .clone()
        .unwrap_or_else(|| old.description.clone());
    before.description_changed = description != old.description;
    // Not something guests get a banner about, so not part of `before`.
    if let Some(limit) = edit
        .plus_one_limit
        .map(|l| l.clamp(0, MAX_PLUS_ONES))
        .filter(|&l| l != old.plus_one_limit)
    {
        t.execute(
            "UPDATE events SET plus_one_limit = ? WHERE id = ?",
            params![limit, event_id],
        )?;
    }
    let rsvp_by = if edit.clear_rsvp_by {
        None
    } else {
        edit.rsvp_by.or(old.rsvp_by)
    };
    if rsvp_by != old.rsvp_by {
        t.execute(
            "UPDATE events SET rsvp_by = CAST(? AS TIMESTAMP) WHERE id = ?",
            params![rsvp_by.map(|d| d.to_string()), event_id],
        )?;
    }
    if before.is_empty() {
        let event =
            get_event(&t, event_id)?.ok_or_else(|| anyhow::anyhow!("event {event_id} vanished"))?;
        t.commit()?;
        return Ok(EditOutcome::Edited(event, None));
    }
    t.execute(
        "UPDATE events SET title = ?, starts_at = CAST(? AS TIMESTAMP), ends_at = CAST(? AS TIMESTAMP), \
         location = ?, description = ? WHERE id = ?",
        params![title, starts_at.to_string(), ends_at.map(|e| e.to_string()), location, description, event_id],
    )?;
    if before.starts_at.is_some() {
        // A new day deserves a new reminder.
        t.execute(
            "UPDATE invitations SET reminded_at = NULL WHERE event_id = ?",
            [event_id],
        )?;
    }
    let change = record_change(&t, event_id, ChangeKind::Edited, &before, edit.note.trim())?;
    let event =
        get_event(&t, event_id)?.ok_or_else(|| anyhow::anyhow!("event {event_id} vanished"))?;
    t.commit()?;
    Ok(EditOutcome::Edited(event, Some(change)))
}

pub enum CancelOutcome {
    Done(Event, EventChange),
    NoSuchEvent,
    /// Cancelling a cancelled event, or restoring one that's on.
    AlreadyThatWay(Event),
}

/// Calls an event off (`cancel = true`) or back on. RSVPs and comments
/// stay, so restoring it puts everything back as it was.
pub fn set_cancelled(
    c: &mut Connection,
    event_id: i64,
    cancel: bool,
    note: &str,
) -> anyhow::Result<CancelOutcome> {
    let t = c.transaction()?;
    let Some(event) = get_event(&t, event_id)? else {
        return Ok(CancelOutcome::NoSuchEvent);
    };
    if event.cancelled == cancel {
        return Ok(CancelOutcome::AlreadyThatWay(event));
    }
    let now = utc_civil(crate::clock::now()).to_string();
    t.execute(
        "UPDATE events SET cancelled_at = CAST(? AS TIMESTAMP) WHERE id = ?",
        params![cancel.then_some(now), event_id],
    )?;
    let kind = if cancel {
        ChangeKind::Cancelled
    } else {
        ChangeKind::Restored
    };
    let change = record_change(&t, event_id, kind, &ChangedFrom::default(), note.trim())?;
    let event =
        get_event(&t, event_id)?.ok_or_else(|| anyhow::anyhow!("event {event_id} vanished"))?;
    t.commit()?;
    Ok(CancelOutcome::Done(event, change))
}

const CHANGE_COLS: &str =
    "ch.id, ch.event_id, strftime(ch.changed_at, '%Y-%m-%dT%H:%M:%S'), ch.kind, ch.before, ch.note";
const CHANGE_COL_COUNT: usize = 6;

fn change_from_row(r: &Row<'_>) -> duckdb::Result<EventChange> {
    let kind: String = r.get(3)?;
    let before: String = r.get(4)?;
    Ok(EventChange {
        id: r.get(0)?,
        event_id: r.get(1)?,
        changed_at: utc_timestamp(r, 2)?,
        kind: match kind.as_str() {
            "cancelled" => ChangeKind::Cancelled,
            "restored" => ChangeKind::Restored,
            _ => ChangeKind::Edited,
        },
        // Unreadable history shouldn't break the page; treat it as "details changed".
        before: serde_json::from_str(&before).unwrap_or(ChangedFrom {
            description_changed: true,
            ..Default::default()
        }),
        note: r.get(5)?,
    })
}

/// What the banners on `event_ids` are built from: each event's latest
/// cancel/restore, and every change of time or place, oldest first.
pub fn banner_changes(c: &Connection, event_ids: &[i64]) -> anyhow::Result<Vec<EventChange>> {
    if event_ids.is_empty() {
        return Ok(Vec::new());
    }
    let ids = event_ids
        .iter()
        .map(i64::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let mut stmt = c.prepare(&format!(
        "SELECT {CHANGE_COLS} FROM event_changes ch WHERE ch.event_id IN ({ids}) ORDER BY ch.changed_at, ch.id"
    ))?;
    let all: Vec<EventChange> = stmt
        .query_map([], change_from_row)?
        .collect::<Result<_, _>>()?;
    let latest_status: Vec<i64> = {
        let mut seen = std::collections::HashMap::new();
        for ch in all.iter().filter(|c| c.kind != ChangeKind::Edited) {
            seen.insert(ch.event_id, ch.id);
        }
        seen.into_values().collect()
    };
    Ok(all
        .into_iter()
        .filter(|c| {
            if c.kind == ChangeKind::Edited {
                c.before.moved()
            } else {
                latest_status.contains(&c.id)
            }
        })
        .collect())
}

/// Changes to events the guest is invited to, newest first, for the feed.
pub fn feed_changes(
    c: &mut Connection,
    guest_id: i64,
    limit: u32,
) -> anyhow::Result<Vec<(EventChange, Event)>> {
    let mut stmt = c.prepare(&format!(
        "SELECT {CHANGE_COLS}, {} FROM event_changes ch JOIN events e ON e.id = ch.event_id \
         WHERE ch.event_id IN (SELECT event_id FROM invitations WHERE guest_id = ?) \
         ORDER BY ch.changed_at DESC, ch.id DESC LIMIT ?",
        event_cols()
    ))?;
    let rows = stmt.query_map(params![guest_id, limit], |r| {
        let change = change_from_row(r)?;
        let event = event_from_row_at(r, CHANGE_COL_COUNT)?;
        Ok((change, event))
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

// ---- Atom feed ------------------------------------------------------------

pub fn guest_by_calendar_token(c: &mut Connection, token: &str) -> anyhow::Result<Option<Guest>> {
    Ok(c.query_row(
        &format!("SELECT {GUEST_COLS} FROM guests WHERE calendar_token = ?"),
        [token],
        guest_from_row,
    )
    .optional()?)
}

pub fn guest_by_feed_token(c: &mut Connection, token: &str) -> anyhow::Result<Option<Guest>> {
    Ok(c.query_row(
        &format!("SELECT {GUEST_COLS} FROM guests WHERE feed_token = ?"),
        [token],
        guest_from_row,
    )
    .optional()?)
}

/// Reads a UTC `TIMESTAMP` column (selected through `strftime(.., SQL_ISO)`).
fn utc_timestamp(r: &Row<'_>, idx: usize) -> duckdb::Result<Timestamp> {
    let civil = parse_datetime(r, idx)?.ok_or(duckdb::Error::InvalidColumnType(
        idx,
        "timestamp".into(),
        Type::Null,
    ))?;
    civil
        .to_zoned_datetime(TimeZone::UTC)
        .map(|z| z.timestamp())
        .map_err(|e| duckdb::Error::FromSqlConversionFailure(idx, Type::Text, Box::new(e)))
}

/// One of the guest's invitations, for their feed.
pub struct FeedInvite {
    pub event: Event,
    pub invited_at: Timestamp,
    pub is_host: bool,
}

/// The guest's most recent invitations, newest first.
pub fn feed_invitations(
    c: &mut Connection,
    guest_id: i64,
    limit: u32,
) -> anyhow::Result<Vec<FeedInvite>> {
    let mut stmt = c.prepare(&format!(
        "SELECT {}, strftime(i.invited_at, {SQL_ISO}), coalesce(i.host, false) \
         FROM invitations i JOIN events e ON e.id = i.event_id \
         WHERE i.guest_id = ? \
         ORDER BY i.invited_at DESC, e.id DESC LIMIT ?",
        event_cols()
    ))?;
    let rows = stmt.query_map(params![guest_id, limit], |r| {
        Ok(FeedInvite {
            event: event_from_row(r)?,
            invited_at: utc_timestamp(r, EVENT_COL_COUNT)?,
            is_host: r.get(EVENT_COL_COUNT + 1)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// One of the guest's invitations, for their calendar subscription.
pub struct CalendarInvite {
    pub event: Event,
    pub response: Option<String>,
    pub is_host: bool,
    pub invited_at: Option<Timestamp>,
    /// Edits, cancellations and restores so far.
    pub changes: i64,
    pub last_change: Option<Timestamp>,
    pub plus_ones: i64,
    pub plus_one_names: String,
}

/// Every event the guest is invited to or hosts, soonest first.
pub fn calendar_invitations(
    c: &mut Connection,
    guest_id: i64,
) -> anyhow::Result<Vec<CalendarInvite>> {
    let mut stmt = c.prepare(&format!(
        "SELECT {}, i.response, coalesce(i.host, false), strftime(i.invited_at, {SQL_ISO}), \
                (SELECT count(*) FROM event_changes ch WHERE ch.event_id = e.id), \
                (SELECT strftime(max(ch.changed_at), {SQL_ISO}) FROM event_changes ch WHERE ch.event_id = e.id), \
                CAST(coalesce(i.plus_ones, 0) AS BIGINT), coalesce(i.plus_one_names, '') \
         FROM invitations i JOIN events e ON e.id = i.event_id \
         WHERE i.guest_id = ? ORDER BY e.starts_at, e.id",
        event_cols()
    ))?;
    let utc = |r: &Row<'_>, idx| -> duckdb::Result<Option<Timestamp>> {
        Ok(parse_datetime(r, idx)?
            .and_then(|d| d.to_zoned_datetime(TimeZone::UTC).ok())
            .map(|z| z.timestamp()))
    };
    let rows = stmt.query_map([guest_id], |r| {
        Ok(CalendarInvite {
            event: event_from_row(r)?,
            response: r.get(EVENT_COL_COUNT)?,
            is_host: r.get(EVENT_COL_COUNT + 1)?,
            invited_at: utc(r, EVENT_COL_COUNT + 2)?,
            changes: r.get(EVENT_COL_COUNT + 3)?,
            last_change: utc(r, EVENT_COL_COUNT + 4)?,
            plus_ones: r.get(EVENT_COL_COUNT + 5)?,
            plus_one_names: r.get(EVENT_COL_COUNT + 6)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// A comment for the guest's feed, with the title of its event.
pub struct FeedComment {
    pub comment: Comment,
    pub event_title: String,
}

/// The most recent comments by others the guest may see, on any event
/// they're invited to: public ones, and private ones on events they host.
/// Not their own: a feed is for news, and they know what they said. Newest
/// first.
pub fn feed_comments(
    c: &mut Connection,
    guest_id: i64,
    limit: u32,
) -> anyhow::Result<Vec<FeedComment>> {
    // Same leading columns as `comment_select`, so `comment_from_row` reads them.
    let mut stmt = c.prepare(&format!(
        "SELECT c.id, c.event_id, c.guest_id, g.name, strftime(c.created_at, {SQL_ISO}), \
                c.content, c.private, coalesce(c.announcement, false), c.parent_id, \
                strftime(c.edited_at, {SQL_ISO}), c.deleted_at IS NOT NULL, e.title \
         FROM comments c \
         JOIN guests g ON g.id = c.guest_id \
         JOIN events e ON e.id = c.event_id \
         WHERE c.event_id IN (SELECT event_id FROM invitations WHERE guest_id = ?) \
           AND c.guest_id <> ? AND c.deleted_at IS NULL \
           AND (NOT c.private \
                OR EXISTS (SELECT 1 FROM comments root WHERE root.id = c.parent_id AND root.guest_id = ?) \
                OR EXISTS (SELECT 1 FROM invitations h \
                           WHERE h.event_id = c.event_id AND h.guest_id = ? AND h.host)) \
         ORDER BY c.created_at DESC, c.id DESC LIMIT ?"
    ))?;
    let rows = stmt.query_map(
        params![guest_id, guest_id, guest_id, guest_id, limit],
        |r| {
            Ok(FeedComment {
                comment: comment_from_row(r)?,
                event_title: r.get(11)?,
            })
        },
    )?;
    Ok(rows.collect::<Result<_, _>>()?)
}

#[cfg(test)]
mod guest_edit_tests {
    use super::*;

    fn db() -> Connection {
        let mut c = Connection::open_in_memory().unwrap();
        init(&mut c).unwrap();
        c
    }

    fn add_guest(c: &Connection, id: i64, name: &str, email: Option<&str>) {
        c.execute(
            "INSERT INTO guests (id, name, email, token, feed_token) VALUES (?, ?, ?, ?, ?)",
            params![id, name, email, new_token(), new_token()],
        )
        .unwrap();
    }

    fn count(c: &Connection, sql: &str) -> i64 {
        c.query_row(sql, [], |r| r.get(0)).unwrap()
    }

    #[test]
    fn update_guest_checks_emails_case_insensitively() {
        let mut c = db();
        add_guest(&c, 1, "Maya", Some("maya@example.test"));
        add_guest(&c, 2, "Theo", None);
        assert!(matches!(
            update_guest(&mut c, 2, None, Some(Some("Maya@Example.test"))).unwrap(),
            UpdateGuest::EmailTaken(g) if g.id == 1
        ));
        // Their own address (in any case) is fine.
        assert!(matches!(
            update_guest(&mut c, 1, None, Some(Some("maya@example.test"))).unwrap(),
            UpdateGuest::Updated(_)
        ));
        let UpdateGuest::Updated(g) =
            update_guest(&mut c, 2, Some("Theodore"), Some(Some("theo@example.test"))).unwrap()
        else {
            panic!()
        };
        assert_eq!(
            (g.name.as_str(), g.email.as_deref()),
            ("Theodore", Some("theo@example.test"))
        );
        let UpdateGuest::Updated(g) = update_guest(&mut c, 2, None, Some(None)).unwrap() else {
            panic!()
        };
        assert_eq!(g.email, None);
        assert!(matches!(
            update_guest(&mut c, 99, Some("x"), None).unwrap(),
            UpdateGuest::NotFound
        ));
    }

    #[test]
    fn normalizing_emails() {
        assert_eq!(
            normalize_email("  Pat@Example.COM ").unwrap().as_deref(),
            Some("pat@example.com")
        );
        assert_eq!(normalize_email("   ").unwrap(), None);
        assert!(normalize_email("pat").is_err());
        assert!(normalize_email("pat@localhost").is_err());
        assert!(normalize_email("p at@example.com").is_err());
    }

    /// Guest 2 is a duplicate of guest 1, with history everywhere a guest
    /// can appear.
    fn merge_fixture() -> Connection {
        let c = db();
        add_guest(&c, 1, "Maya", None);
        add_guest(&c, 2, "Maya R", Some("maya@example.test"));
        add_guest(&c, 3, "Added by 2", None);
        c.execute_batch(
            "UPDATE guests SET can_create_events = true WHERE id = 2;
             UPDATE guests SET added_by = 2 WHERE id = 3;
             INSERT INTO events (id, title, starts_at, created_by) VALUES
                 (10, 'Both invited', TIMESTAMP '2030-01-01 19:00', NULL),
                 (11, 'Only 2', TIMESTAMP '2030-02-01 19:00', NULL),
                 (12, 'Made by 2', TIMESTAMP '2030-03-01 19:00', 2);
             INSERT INTO invitations (event_id, guest_id, response, host, invited_by, invited_at) VALUES
                 (10, 1, NULL, false, NULL, TIMESTAMP '2029-12-02 00:00'),
                 (10, 2, 'yes', true, NULL, TIMESTAMP '2029-12-01 00:00'),
                 (11, 2, 'no', false, NULL, TIMESTAMP '2029-12-01 00:00'),
                 (12, 2, 'yes', true, NULL, TIMESTAMP '2029-12-01 00:00'),
                 (12, 3, NULL, false, 2, TIMESTAMP '2029-12-01 00:00');
             INSERT INTO comments (event_id, guest_id, created_at, content) VALUES
                 (10, 2, TIMESTAMP '2029-12-03 00:00', 'see you there');
             INSERT INTO settings (key, value) VALUES ('default_host_id', '2');",
        )
        .unwrap();
        c
    }

    #[test]
    fn merge_dry_run_reports_and_changes_nothing() {
        let mut c = merge_fixture();
        let MergeGuests::Merged(m) = merge_guests(&mut c, 1, 2, true).unwrap() else {
            panic!()
        };
        assert_eq!(
            (
                m.invitations_combined,
                m.invitations_moved,
                m.comments_moved
            ),
            (1, 2, 1)
        );
        assert_eq!(
            (m.events_moved, m.guests_added_moved, m.invites_sent_moved),
            (1, 1, 1)
        );
        assert!(m.default_host_moved && m.email_moved);
        assert_eq!(m.kept.email.as_deref(), Some("maya@example.test"));
        assert_eq!(
            count(&c, "SELECT count(*) FROM guests WHERE id = 2"),
            1,
            "dry run deleted the guest"
        );
        assert_eq!(
            count(&c, "SELECT count(*) FROM invitations WHERE guest_id = 2"),
            3
        );
    }

    #[test]
    fn merge_moves_everything_and_deletes_the_duplicate() {
        let mut c = merge_fixture();
        let MergeGuests::Merged(m) = merge_guests(&mut c, 1, 2, false).unwrap() else {
            panic!()
        };
        assert_eq!(m.kept.name, "Maya", "the kept guest keeps their name");
        assert!(m.kept.can_create_events);
        assert!(get_guest(&c, 2).unwrap().is_none());
        assert_eq!(
            get_guest(&c, 1).unwrap().unwrap().email.as_deref(),
            Some("maya@example.test")
        );

        // Event 10: one invitation, host (from 2), RSVP from 2 since 1 had none, earliest invite.
        let (resp, host, invited): (Option<String>, bool, String) = c
            .query_row(
                "SELECT response, host, CAST(invited_at AS VARCHAR) FROM invitations WHERE event_id = 10 AND guest_id = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(
            (resp.as_deref(), host, invited.as_str()),
            (Some("yes"), true, "2029-12-01 00:00:00")
        );
        assert_eq!(
            count(&c, "SELECT count(*) FROM invitations WHERE event_id = 10"),
            1
        );
        assert_eq!(
            count(&c, "SELECT count(*) FROM invitations WHERE guest_id = 1"),
            3
        );
        assert_eq!(
            count(
                &c,
                "SELECT count(*) FROM invitations WHERE guest_id = 2 OR invited_by = 2"
            ),
            0
        );
        assert_eq!(
            count(
                &c,
                "SELECT count(*) FROM invitations WHERE event_id = 12 AND guest_id = 3 AND invited_by = 1"
            ),
            1
        );
        assert_eq!(
            count(&c, "SELECT count(*) FROM comments WHERE guest_id = 1"),
            1
        );
        assert_eq!(
            count(&c, "SELECT count(*) FROM events WHERE created_by = 1"),
            1
        );
        assert_eq!(
            count(&c, "SELECT count(*) FROM guests WHERE added_by = 1"),
            1
        );
        assert_eq!(default_host(&c).unwrap().unwrap().id, 1);
    }

    #[test]
    fn merge_keeps_the_kept_guests_own_email_and_rsvp() {
        let mut c = merge_fixture();
        c.execute_batch(
            "UPDATE guests SET email = 'maya.r@example.test' WHERE id = 1;
             UPDATE invitations SET response = 'maybe' WHERE event_id = 10 AND guest_id = 1;",
        )
        .unwrap();
        let MergeGuests::Merged(m) = merge_guests(&mut c, 1, 2, false).unwrap() else {
            panic!()
        };
        assert!(!m.email_moved);
        assert_eq!(m.kept.email.as_deref(), Some("maya.r@example.test"));
        assert_eq!(
            count(
                &c,
                "SELECT count(*) FROM invitations WHERE event_id = 10 AND guest_id = 1 AND response = 'maybe'"
            ),
            1
        );
        // The removed guest's address is free for someone else now.
        add_guest(&c, 4, "New", Some("maya@example.test"));
    }

    #[test]
    fn email_change_waits_for_confirmation() {
        let mut c = db();
        add_guest(&c, 1, "Maya", Some("old@example.test"));
        add_guest(&c, 2, "Theo", Some("theo@example.test"));
        let RequestEmailChange::Pending { token } =
            request_email_change(&mut c, 1, "new@example.test").unwrap()
        else {
            panic!()
        };
        assert_eq!(
            get_guest(&c, 1).unwrap().unwrap().email.as_deref(),
            Some("old@example.test")
        );
        let (g, email) = pending_email_change(&c, &token).unwrap().unwrap();
        assert_eq!((g.id, email.as_str()), (1, "new@example.test"));
        assert!(
            matches!(confirm_email_change(&mut c, &token).unwrap(), ConfirmEmailChange::Done(g) if g.email.as_deref() == Some("new@example.test"))
        );
        // Single use.
        assert!(matches!(
            confirm_email_change(&mut c, &token).unwrap(),
            ConfirmEmailChange::Invalid
        ));
        assert!(matches!(
            confirm_email_change(&mut c, "nope").unwrap(),
            ConfirmEmailChange::Invalid
        ));
    }

    #[test]
    fn email_change_requests_are_rate_limited_even_when_taken() {
        let mut c = db();
        add_guest(&c, 1, "Maya", None);
        add_guest(&c, 2, "Theo", Some("theo@example.test"));
        assert!(matches!(
            request_email_change(&mut c, 1, "THEO@example.test").unwrap(),
            RequestEmailChange::Taken
        ));
        assert!(matches!(
            request_email_change(&mut c, 1, "free@example.test").unwrap(),
            RequestEmailChange::TooSoon(_)
        ));
        assert!(matches!(
            request_email_change(&mut c, 99, "x@example.test").unwrap(),
            RequestEmailChange::NotFound
        ));
    }

    #[test]
    fn email_change_links_expire_and_lose_races() {
        let mut c = db();
        add_guest(&c, 1, "Maya", None);
        add_guest(&c, 2, "Theo", None);
        let RequestEmailChange::Pending { token } =
            request_email_change(&mut c, 1, "shared@example.test").unwrap()
        else {
            panic!()
        };
        // Someone else gets the address (the admin, say) before Maya clicks.
        update_guest(&mut c, 2, None, Some(Some("shared@example.test"))).unwrap();
        assert!(matches!(
            confirm_email_change(&mut c, &token).unwrap(),
            ConfirmEmailChange::Taken
        ));
        assert_eq!(get_guest(&c, 1).unwrap().unwrap().email, None);

        c.execute("UPDATE guests SET email_change_requested_at = NULL", [])
            .unwrap();
        let RequestEmailChange::Pending { token } =
            request_email_change(&mut c, 1, "maya@example.test").unwrap()
        else {
            panic!()
        };
        c.execute(
            "UPDATE email_changes SET created_at = created_at - INTERVAL 25 HOUR",
            [],
        )
        .unwrap();
        assert!(pending_email_change(&c, &token).unwrap().is_none());
        assert!(matches!(
            confirm_email_change(&mut c, &token).unwrap(),
            ConfirmEmailChange::Invalid
        ));
    }

    #[test]
    fn setting_an_email_directly_cancels_a_pending_change() {
        let mut c = db();
        add_guest(&c, 1, "Maya", None);
        let RequestEmailChange::Pending { token } =
            request_email_change(&mut c, 1, "a@example.test").unwrap()
        else {
            panic!()
        };
        update_guest(&mut c, 1, None, Some(Some("b@example.test"))).unwrap();
        assert!(matches!(
            confirm_email_change(&mut c, &token).unwrap(),
            ConfirmEmailChange::Invalid
        ));
        assert_eq!(
            get_guest(&c, 1).unwrap().unwrap().email.as_deref(),
            Some("b@example.test")
        );
    }

    #[test]
    fn merge_refuses_nonsense() {
        let mut c = merge_fixture();
        assert!(matches!(
            merge_guests(&mut c, 1, 1, false).unwrap(),
            MergeGuests::SameGuest
        ));
        assert!(matches!(
            merge_guests(&mut c, 1, 99, false).unwrap(),
            MergeGuests::NotFound(99)
        ));
        assert!(matches!(
            merge_guests(&mut c, 99, 1, false).unwrap(),
            MergeGuests::NotFound(99)
        ));
    }
}

#[cfg(test)]
mod host_request_tests {
    use super::*;

    fn db() -> Connection {
        let mut c = Connection::open_in_memory().unwrap();
        init(&mut c).unwrap();
        c.execute(
            "INSERT INTO guests (id, name, token, feed_token) VALUES (1, 'Ben', ?, ?)",
            params![new_token(), new_token()],
        )
        .unwrap();
        c
    }

    #[test]
    fn one_request_until_the_admin_answers() {
        let mut c = db();
        assert!(matches!(
            ask_to_host(&mut c, 1).unwrap(),
            Some(AskToHost::Asked(_))
        ));
        let first = host_request(&c, 1).unwrap().expect("waiting");
        assert!(
            matches!(ask_to_host(&mut c, 1).unwrap(), Some(AskToHost::AlreadyAsked(w)) if w == first),
            "asking again changes nothing"
        );
        assert_eq!(host_requests(&c).unwrap().len(), 1);

        // No: they may ask again.
        deny_host(&mut c, 1).unwrap();
        assert!(host_request(&c, 1).unwrap().is_none());
        assert!(host_requests(&c).unwrap().is_empty());
        assert!(matches!(
            ask_to_host(&mut c, 1).unwrap(),
            Some(AskToHost::Asked(_))
        ));

        // Yes: the request is answered, and they host from now on.
        set_can_create_events(&mut c, 1, true).unwrap();
        assert!(host_request(&c, 1).unwrap().is_none());
        assert!(matches!(
            ask_to_host(&mut c, 1).unwrap(),
            Some(AskToHost::AlreadyHost)
        ));
        assert!(ask_to_host(&mut c, 99).unwrap().is_none(), "no such guest");
    }
}

#[cfg(test)]
mod rotate_tests {
    use super::*;

    fn db() -> Connection {
        let mut c = Connection::open_in_memory().unwrap();
        init(&mut c).unwrap();
        c.execute(
            "INSERT INTO guests (id, name, token, feed_token) VALUES (1, 'Ben', 'link', 'feed')",
            [],
        )
        .unwrap();
        c
    }

    fn tokens(c: &Connection) -> (String, String) {
        c.query_row(
            "SELECT token, feed_token FROM guests WHERE id = 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap()
    }

    #[test]
    fn a_new_link_keeps_the_feed() {
        let mut c = db();
        assert!(matches!(
            self_rotate(&mut c, 1, Rotate::Link).unwrap(),
            Some(SelfRotate::Done(_))
        ));
        let (link, feed) = tokens(&c);
        assert_ne!(link, "link");
        assert_eq!(feed, "feed");

        // Each has its own rate limit: a new feed right after a new link is fine.
        assert!(matches!(
            self_rotate(&mut c, 1, Rotate::Feed).unwrap(),
            Some(SelfRotate::Done(_))
        ));
        let (link2, feed2) = tokens(&c);
        assert_eq!(link2, link, "a new feed keeps the link");
        assert_ne!(feed2, "feed");
        assert!(matches!(
            self_rotate(&mut c, 1, Rotate::Feed).unwrap(),
            Some(SelfRotate::TooSoon(_))
        ));
    }

    #[test]
    fn calendar_and_feed_reset_apart() {
        let mut c = db();
        // Before rc4 the calendar used the feed's address; upgrading keeps it.
        init(&mut c).unwrap();
        assert_eq!(
            guest_by_calendar_token(&mut c, "feed").unwrap().unwrap().id,
            1
        );
        assert!(matches!(
            self_rotate(&mut c, 1, Rotate::Calendar).unwrap(),
            Some(SelfRotate::Done(_))
        ));
        let g = guest_by_feed_token(&mut c, "feed")
            .unwrap()
            .expect("a new calendar keeps the feed");
        assert_ne!(g.calendar_token, "feed");
        assert!(
            guest_by_calendar_token(&mut c, "feed").unwrap().is_none(),
            "the old calendar address is gone"
        );
        assert!(
            matches!(
                self_rotate(&mut c, 1, Rotate::Feed).unwrap(),
                Some(SelfRotate::Done(_))
            ),
            "own rate limit"
        );
        assert_eq!(
            guest_by_calendar_token(&mut c, &g.calendar_token)
                .unwrap()
                .unwrap()
                .id,
            1,
            "a new feed keeps the calendar"
        );
        // New guests get two different addresses.
        let mut fresh = Connection::open_in_memory().unwrap();
        init(&mut fresh).unwrap();
        let CreateGuest::Created(new) = create_guest(&mut fresh, "Theo", None).unwrap() else {
            panic!()
        };
        assert_ne!(new.feed_token, new.calendar_token);
    }

    #[test]
    fn the_admin_replaces_the_feed_only_when_asked() {
        let mut c = db();
        rotate_token(&mut c, 1, false, false).unwrap().unwrap();
        assert_eq!(tokens(&c).1, "feed");
        rotate_token(&mut c, 1, true, false).unwrap().unwrap();
        assert_ne!(tokens(&c).1, "feed");
    }
}

#[cfg(test)]
mod sign_in_tests {
    use super::*;

    fn db() -> Connection {
        let mut c = Connection::open_in_memory().unwrap();
        init(&mut c).unwrap();
        c.execute(
            "INSERT INTO guests (id, name, email, token, feed_token) VALUES (1, 'Rosa', 'rosa@example.test', 'link', 'feed')",
            [],
        )
        .unwrap();
        c
    }

    fn backdate(c: &Connection, mins: i64) {
        c.execute(
            &format!(
                "UPDATE sign_in_links SET created_at = created_at - INTERVAL {mins} MINUTE; \
                 UPDATE guests SET sign_in_requested_at = sign_in_requested_at - INTERVAL {mins} MINUTE"
            ),
            [],
        )
        .unwrap();
    }

    #[test]
    fn only_a_guests_address_gets_a_link() {
        let mut c = db();
        assert!(
            request_sign_in(&mut c, "nobody@example.test")
                .unwrap()
                .is_none()
        );
        assert!(request_sign_in(&mut c, "  ").unwrap().is_none());
        let (g, _) = request_sign_in(&mut c, " Rosa@Example.TEST ")
            .unwrap()
            .expect("case and spaces don't matter");
        assert_eq!(g.id, 1);
    }

    #[test]
    fn a_link_works_once() {
        let mut c = db();
        let (_, token) = request_sign_in(&mut c, "rosa@example.test")
            .unwrap()
            .unwrap();
        assert_eq!(
            sign_in_link(&c, &token).unwrap().unwrap().id,
            1,
            "looking doesn't use it up"
        );
        let (g, claimed) = use_sign_in_link(&mut c, &token).unwrap().unwrap();
        assert_eq!(
            (g.token.as_str(), claimed),
            ("link", false),
            "signs in with their private link"
        );
        assert!(use_sign_in_link(&mut c, &token).unwrap().is_none());
        assert!(use_sign_in_link(&mut c, "nope").unwrap().is_none());
    }

    #[test]
    fn links_expire_and_are_rate_limited() {
        let mut c = db();
        let (_, first) = request_sign_in(&mut c, "rosa@example.test")
            .unwrap()
            .unwrap();
        assert!(
            request_sign_in(&mut c, "rosa@example.test")
                .unwrap()
                .is_none(),
            "too soon for another"
        );
        backdate(&c, 3);
        let (_, second) = request_sign_in(&mut c, "rosa@example.test")
            .unwrap()
            .unwrap();
        assert!(
            sign_in_link(&c, &first).unwrap().is_some(),
            "the earlier email still works"
        );
        backdate(&c, 3 * 24 * 60 + 1);
        assert!(
            use_sign_in_link(&mut c, &second).unwrap().is_none(),
            "expired after 3 days"
        );
    }

    #[test]
    fn signing_in_claims_a_first_link() {
        let mut c = db();
        c.execute("UPDATE guests SET added_by = 1 WHERE id = 1", [])
            .unwrap();
        let (_, token) = request_sign_in(&mut c, "rosa@example.test")
            .unwrap()
            .unwrap();
        let (g, claimed) = use_sign_in_link(&mut c, &token).unwrap().unwrap();
        assert!(claimed);
        assert_ne!(g.token, "link", "the link the host saw stops working");
    }
}

#[cfg(test)]
mod plus_one_tests {
    use super::*;

    fn db() -> (Connection, i64) {
        let mut c = Connection::open_in_memory().unwrap();
        init(&mut c).unwrap();
        for (id, name, email) in [
            (1, "Ines", "ines@example.test"),
            (2, "Ben", "ben@example.test"),
        ] {
            c.execute(
                "INSERT INTO guests (id, name, email, token, feed_token) VALUES (?, ?, ?, ?, ?)",
                params![id, name, email, new_token(), new_token()],
            )
            .unwrap();
        }
        let new = NewEventRow {
            title: "Dinner",
            starts_at: "2099-05-15T18:00".parse().unwrap(),
            ends_at: None,
            location: "Ines's",
            description: "",
            plus_one_limit: 2,
            rsvp_by: None,
            host_ids: &[1],
            created_by: None,
        };
        let CreateEvent::Created(e) = create_event(&mut c, new).unwrap() else {
            panic!()
        };
        invite_in(&c, e.id, 2).unwrap();
        (c, e.id)
    }

    fn rsvp(c: &mut Connection, event: i64, response: &str, n: i64, names: &str) -> RsvpOutcome {
        let now: DateTime = "2099-01-01T00:00".parse().unwrap();
        let answer = RsvpAnswer {
            response,
            plus_ones: n,
            plus_one_names: names,
            host_note: None,
            private: false,
        };
        set_rsvp(c, event, 2, &answer, now, jiff::SignedDuration::ZERO).unwrap()
    }

    #[test]
    fn plus_ones_count_up_to_the_limit() {
        let (mut c, ev) = db();
        assert!(matches!(
            rsvp(&mut c, ev, "yes", 3, ""),
            RsvpOutcome::TooManyPlusOnes(2)
        ));
        assert!(matches!(
            rsvp(&mut c, ev, "yes", 2, " Carmen, Luis "),
            RsvpOutcome::Saved
        ));
        let i = guest_invitation(&mut c, 2, ev).unwrap().unwrap();
        assert_eq!(
            (i.plus_ones, i.plus_one_names.as_str()),
            (2, "Carmen, Luis")
        );
        assert_eq!(
            (i.counts.yes, i.counts.plus_ones),
            (2, 2),
            "host + Ben going, Ben bringing 2"
        );
        let rows = rsvps_for_event(&mut c, ev).unwrap();
        assert_eq!(rows.iter().map(|r| r.plus_ones).sum::<i64>(), 2);

        // Only a yes brings anyone.
        assert!(matches!(
            rsvp(&mut c, ev, "maybe", 2, "Carmen"),
            RsvpOutcome::Saved
        ));
        let i = guest_invitation(&mut c, 2, ev).unwrap().unwrap();
        assert_eq!(
            (i.plus_ones, i.plus_one_names.as_str(), i.counts.plus_ones),
            (0, "", 0)
        );
    }

    #[test]
    fn lowering_the_limit_keeps_rsvps() {
        let (mut c, ev) = db();
        rsvp(&mut c, ev, "yes", 2, "");
        let edit = EventEdit {
            plus_one_limit: Some(0),
            ..Default::default()
        };
        let EditOutcome::Edited(e, change) = edit_event(&mut c, ev, &edit).unwrap() else {
            panic!()
        };
        assert_eq!(e.plus_one_limit, 0);
        assert!(change.is_none(), "no banner for guests");
        assert_eq!(
            guest_invitation(&mut c, 2, ev).unwrap().unwrap().plus_ones,
            2
        );
        assert!(matches!(
            rsvp(&mut c, ev, "yes", 1, ""),
            RsvpOutcome::TooManyPlusOnes(0)
        ));
    }

    #[test]
    fn asking_the_host_to_invite_someone() {
        let (mut c, ev) = db();
        let now: DateTime = "2099-01-01T00:00".parse().unwrap();
        let RequestInvite::Requested(r, hosts) =
            request_invite(&mut c, ev, 2, "Carmen", None, now).unwrap()
        else {
            panic!()
        };
        assert_eq!(hosts.iter().map(|h| h.id).collect::<Vec<_>>(), vec![1]);
        assert_eq!(r.requested_by_name, "Ben");
        assert!(matches!(
            request_invite(&mut c, ev, 2, "Ines again", Some("INES@example.test"), now).unwrap(),
            RequestInvite::AlreadyInvited(n) if n == "Ines"
        ));
        assert!(matches!(
            request_invite(&mut c, ev, 99, "X", None, now).unwrap(),
            RequestInvite::NotInvited
        ));
        let later: DateTime = "2099-06-01T00:00".parse().unwrap();
        assert!(matches!(
            request_invite(&mut c, ev, 2, "X", None, later).unwrap(),
            RequestInvite::Closed
        ));
        for i in 1..MAX_PENDING_INVITE_REQUESTS {
            assert!(matches!(
                request_invite(&mut c, ev, 2, &format!("P{i}"), None, now).unwrap(),
                RequestInvite::Requested(..)
            ));
        }
        assert!(matches!(
            request_invite(&mut c, ev, 2, "One more", None, now).unwrap(),
            RequestInvite::TooMany
        ));

        assert_eq!(
            pending_invite_requests(&c, ev).unwrap().len() as i64,
            MAX_PENDING_INVITE_REQUESTS
        );
        assert!(
            resolve_invite_request(&mut c, ev, r.id, "declined")
                .unwrap()
                .is_some()
        );
        assert!(
            resolve_invite_request(&mut c, ev, r.id, "invited")
                .unwrap()
                .is_none(),
            "answered once"
        );
        assert_eq!(
            my_invite_requests(&c, ev, 2)
                .unwrap()
                .iter()
                .find(|m| m.id == r.id)
                .unwrap()
                .outcome
                .as_deref(),
            Some("declined")
        );
        assert_eq!(
            feed_invite_requests(&c, 1, 50).unwrap().len() as i64,
            MAX_PENDING_INVITE_REQUESTS
        );
        assert!(
            feed_invite_requests(&c, 2, 50).unwrap().is_empty(),
            "only hosts get them in their feed"
        );
    }
}

#[cfg(test)]
mod notification_tests {
    use super::*;

    /// Ben said yes to a party at `starts`, invited `invited_hours_ago`.
    fn db(starts: &str, invited_hours_ago: i64) -> (Connection, i64) {
        let mut c = Connection::open_in_memory().unwrap();
        init(&mut c).unwrap();
        for (id, name) in [(1, "Ines"), (2, "Ben")] {
            c.execute(
                "INSERT INTO guests (id, name, email, token, feed_token) VALUES (?, ?, ?, ?, ?)",
                params![
                    id,
                    name,
                    format!("{name}@example.test"),
                    new_token(),
                    new_token()
                ],
            )
            .unwrap();
        }
        let new = NewEventRow {
            title: "Dinner",
            starts_at: starts.parse().unwrap(),
            ends_at: None,
            location: "Ines's",
            description: "",
            plus_one_limit: 1,
            rsvp_by: None,
            host_ids: &[1],
            created_by: None,
        };
        let CreateEvent::Created(e) = create_event(&mut c, new).unwrap() else {
            panic!()
        };
        invite_in(&c, e.id, 2).unwrap();
        // Reminders are opt-in; these two opted in.
        c.execute("UPDATE guests SET email_reminders = true", [])
            .unwrap();
        c.execute(
            &format!(
                "UPDATE invitations SET response = 'yes', invited_at = invited_at - INTERVAL {invited_hours_ago} HOUR \
                 WHERE guest_id = 2"
            ),
            [],
        )
        .unwrap();
        (c, e.id)
    }

    fn due(c: &mut Connection, now: &str) -> Vec<String> {
        take_due_reminders(c, now.parse().unwrap(), crate::clock::now())
            .unwrap()
            .into_iter()
            .map(|(r, _)| r.guest.name)
            .collect()
    }

    #[test]
    fn reminds_once_the_day_before() {
        let (mut c, _) = db("2099-05-15T18:00", 48);
        c.execute(
            "UPDATE invitations SET invited_at = invited_at - INTERVAL 48 HOUR WHERE guest_id = 1",
            [],
        )
        .unwrap();
        assert!(
            due(&mut c, "2099-05-14T17:00").is_empty(),
            "more than a day ahead"
        );
        // Not the host, Ines: it's her party.
        assert_eq!(due(&mut c, "2099-05-14T19:00"), vec!["Ben"]);
        assert!(due(&mut c, "2099-05-14T20:00").is_empty(), "only once");
    }

    #[test]
    fn no_reminder_for_a_fresh_invite_no_or_cancelled() {
        let (mut c, ev) = db("2099-05-15T18:00", 1);
        c.execute(
            "UPDATE invitations SET invited_at = invited_at - INTERVAL 48 HOUR WHERE guest_id = 1",
            [],
        )
        .unwrap();
        assert!(
            due(&mut c, "2099-05-14T19:00").is_empty(),
            "Ben was only just invited (and Ines hosts)"
        );

        let (mut c, ev2) = db("2099-05-15T18:00", 48);
        c.execute(
            "UPDATE invitations SET response = 'no' WHERE guest_id = 2",
            [],
        )
        .unwrap();
        set_cancelled(&mut c, ev2, true, "").unwrap();
        assert!(due(&mut c, "2099-05-14T19:00").is_empty());
        let _ = ev;
    }

    #[test]
    fn a_new_day_gets_a_new_reminder_and_email_can_be_turned_off() {
        let (mut c, ev) = db("2099-05-15T18:00", 48);
        let mut prefs = email_prefs(&c, 1).unwrap();
        prefs.changes = false;
        set_email_prefs(&c, 1, &prefs).unwrap();
        assert!(!email_prefs(&c, 1).unwrap().changes);
        assert_eq!(due(&mut c, "2099-05-14T19:00"), vec!["Ben"]);
        let edit = EventEdit {
            starts_at: Some("2099-05-22T18:00".parse().unwrap()),
            ..Default::default()
        };
        edit_event(&mut c, ev, &edit).unwrap();
        assert_eq!(due(&mut c, "2099-05-21T19:00"), vec!["Ben"]);
        assert_eq!(
            recipients(&c, ev, None, EmailKind::Changes).unwrap().len(),
            1,
            "Ines turned changes off"
        );
        assert_eq!(
            recipients(&c, ev, None, EmailKind::Invites).unwrap().len(),
            2,
            "but not invitations"
        );
    }

    #[test]
    fn announcement_emails_follow_change_emails_until_chosen() {
        let (c, ev) = db("2099-05-15T18:00", 48);
        let told = |c: &Connection, kind| {
            recipients(c, ev, None, kind)
                .unwrap()
                .into_iter()
                .map(|r| r.guest.id)
                .collect::<Vec<_>>()
        };
        assert!(email_prefs(&c, 1).unwrap().announcements);
        // Someone who turned change emails off before announcements had
        // their own choice doesn't start getting them.
        c.execute(
            "UPDATE guests SET email_changes = false, email_announcements = NULL WHERE id = 1",
            [],
        )
        .unwrap();
        assert!(!email_prefs(&c, 1).unwrap().announcements);
        assert!(!told(&c, EmailKind::Announcements).contains(&1));
        // Once chosen, each is its own.
        let p = email_prefs(&c, 1).unwrap();
        set_email_prefs(
            &c,
            1,
            &EmailPrefs {
                announcements: true,
                ..p
            },
        )
        .unwrap();
        assert!(told(&c, EmailKind::Announcements).contains(&1));
        assert!(!told(&c, EmailKind::Changes).contains(&1));
    }

    #[test]
    fn browser_notifications_follow_their_own_choices_and_sign_ins() {
        let (c, ev) = db("2099-05-15T18:00", 48);
        // Ben has no email: only a browser can reach him.
        c.execute("UPDATE guests SET email = NULL WHERE id = 2", [])
            .unwrap();
        let told = |c: &Connection, kind| {
            recipients(c, ev, None, kind)
                .unwrap()
                .into_iter()
                .map(|r| (r.guest.id, r.by_email, r.by_push))
                .collect::<Vec<_>>()
        };
        assert_eq!(told(&c, EmailKind::Changes), vec![(1, true, false)]);

        let session = create_session(&c, 2).unwrap();
        let sub = crate::push::Subscription {
            endpoint: "https://push.example.net/ben".into(),
            p256dh: "BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4"
                .into(),
            auth: "BTBZMqHH6r4Tts7J_aSIgg".into(),
        };
        save_push_subscription(&c, 2, &session, &sub, crate::clock::now()).unwrap();
        // Subscribing again from the same browser doesn't double up.
        save_push_subscription(&c, 2, &session, &sub, crate::clock::now()).unwrap();
        assert_eq!(push_browsers(&c, 2).unwrap(), 1);
        assert_eq!(push_subscriptions(&c, &[2]).unwrap().len(), 1);
        assert_eq!(
            told(&c, EmailKind::Changes),
            vec![(1, true, false), (2, false, true)]
        );

        // Every kind is on in browsers until he turns one off.
        let mut p = push_prefs(&c, 2).unwrap();
        assert!(
            p.invites && p.announcements && p.changes && p.reminders && p.requests && p.replies
        );
        p.announcements = false;
        set_push_prefs(&c, 2, &p).unwrap();
        assert_eq!(told(&c, EmailKind::Announcements), vec![(1, true, false)]);
        assert_eq!(told(&c, EmailKind::Changes).len(), 2);

        // Signing that browser out stops its notifications.
        end_session(&c, &session).unwrap();
        assert_eq!(told(&c, EmailKind::Changes), vec![(1, true, false)]);
        assert_eq!(push_browsers(&c, 2).unwrap(), 0);
        assert!(push_subscriptions(&c, &[2]).unwrap().is_empty());

        // A browser turning them off (or its push service saying it's gone)
        // forgets it; only its own guest can turn it off.
        let session = create_session(&c, 2).unwrap();
        save_push_subscription(&c, 2, &session, &sub, crate::clock::now()).unwrap();
        delete_push_subscription(&c, &sub.endpoint, Some(1)).unwrap();
        assert_eq!(push_browsers(&c, 2).unwrap(), 1);
        delete_push_subscription(&c, &sub.endpoint, Some(2)).unwrap();
        assert_eq!(push_browsers(&c, 2).unwrap(), 0);

        // A browser that finds it has no subscription anymore (blocked in
        // its settings) clears what the site kept for it, and only that.
        let other = create_session(&c, 2).unwrap();
        let other_sub = crate::push::Subscription {
            endpoint: "https://push.example.net/ben-laptop".into(),
            ..sub.clone()
        };
        save_push_subscription(&c, 2, &session, &sub, crate::clock::now()).unwrap();
        save_push_subscription(&c, 2, &other, &other_sub, crate::clock::now()).unwrap();
        delete_session_push_subscriptions(&c, &session).unwrap();
        let left = push_subscriptions(&c, &[2]).unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].1.endpoint, other_sub.endpoint);
    }

    #[test]
    fn reminders_and_request_emails_are_opt_in() {
        let (mut c, ev) = db("2099-05-15T18:00", 48);
        c.execute("UPDATE guests SET email_reminders = NULL", [])
            .unwrap(); // as a new guest
        let fresh = email_prefs(&c, 2).unwrap();
        assert!(fresh.invites && fresh.changes && !fresh.reminders && !fresh.requests);
        assert_eq!(fresh.digest, "off");
        assert!(
            due(&mut c, "2099-05-14T19:00").is_empty(),
            "Ben never asked for reminders"
        );
        assert!(
            recipients(&c, ev, None, EmailKind::Requests)
                .unwrap()
                .is_empty()
        );
        set_email_prefs(
            &c,
            2,
            &EmailPrefs {
                reminders: true,
                requests: true,
                ..fresh
            },
        )
        .unwrap();
        assert_eq!(
            recipients(&c, ev, None, EmailKind::Requests).unwrap().len(),
            1
        );
        let edit = EventEdit {
            starts_at: Some("2099-05-22T18:00".parse().unwrap()),
            ..Default::default()
        };
        edit_event(&mut c, ev, &edit).unwrap();
        assert_eq!(due(&mut c, "2099-05-21T19:00"), vec!["Ben"]);
    }

    #[test]
    fn turning_everything_off_before_carries_over() {
        let (mut c, _) = db("2099-05-15T18:00", 48);
        c.execute(
            "UPDATE guests SET email_notifications = false WHERE id = 2",
            [],
        )
        .unwrap();
        init(&mut c).unwrap();
        let p = email_prefs(&c, 2).unwrap();
        assert!(!p.invites && !p.changes && !p.reminders && !p.requests);
        assert!(
            email_prefs(&c, 1).unwrap().invites,
            "Ines never turned it off"
        );
        // Only once: turning invitations back on sticks after the next start.
        set_email_prefs(&c, 2, &EmailPrefs { invites: true, ..p }).unwrap();
        init(&mut c).unwrap();
        assert!(email_prefs(&c, 2).unwrap().invites);
    }

    fn now() -> Timestamp {
        "2099-05-01T12:00:00Z".parse().unwrap()
    }

    #[test]
    fn only_hosts_announce() {
        let (mut c, ev) = db("2099-05-15T18:00", 48);
        let ben = add_comment(
            &mut c,
            ev,
            2,
            NewComment {
                content: "Hear ye",
                private: false,
                announce: true,
                parent: None,
            },
            now(),
        )
        .unwrap();
        assert!(
            matches!(
                ben,
                CommentAdded::Added {
                    announcement: false,
                    ..
                }
            ),
            "Ben isn't a host"
        );
        let ines = add_comment(
            &mut c,
            ev,
            1,
            NewComment {
                content: "Bring a coat",
                private: false,
                announce: true,
                parent: None,
            },
            now(),
        )
        .unwrap();
        assert!(matches!(
            ines,
            CommentAdded::Added {
                announcement: true,
                ..
            }
        ));
        let private = add_comment(
            &mut c,
            ev,
            1,
            NewComment {
                content: "Secret",
                private: true,
                announce: true,
                parent: None,
            },
            now(),
        )
        .unwrap();
        assert!(
            matches!(
                private,
                CommentAdded::Added {
                    announcement: false,
                    ..
                }
            ),
            "private isn't announced"
        );
        let a = announcements(&c, &[ev]).unwrap();
        assert_eq!(
            a.iter().map(|x| x.content.as_str()).collect::<Vec<_>>(),
            vec!["Bring a coat"]
        );
        assert_eq!(
            add_comment(
                &mut c,
                ev,
                99,
                NewComment {
                    content: "Hi",
                    private: false,
                    announce: false,
                    parent: None
                },
                now()
            )
            .unwrap(),
            CommentAdded::NotInvited
        );
    }

    #[test]
    fn host_note_rides_the_rsvp() {
        let (mut c, ev) = db("2099-05-15T18:00", 48);
        let at: DateTime = "2099-05-01T12:00".parse().unwrap();
        let grace = jiff::SignedDuration::from_hours(1);
        let answer = RsvpAnswer {
            response: "yes",
            plus_ones: 0,
            plus_one_names: "",
            host_note: Some(" No nuts "),
            private: false,
        };
        set_rsvp(&mut c, ev, 2, &answer, at, grace).unwrap();
        // The list's form doesn't carry the note, and leaves it alone.
        let answer = RsvpAnswer {
            response: "maybe",
            plus_ones: 0,
            plus_one_names: "",
            host_note: None,
            private: false,
        };
        set_rsvp(&mut c, ev, 2, &answer, at, grace).unwrap();
        assert_eq!(
            guest_invitation(&mut c, 2, ev).unwrap().unwrap().host_note,
            "No nuts"
        );
        let rows = rsvps_for_event(&mut c, ev).unwrap();
        assert_eq!(
            rows.iter().find(|r| r.guest.id == 2).unwrap().host_note,
            "No nuts"
        );
    }

    #[test]
    fn private_answers_hide_names_not_numbers() {
        let (mut c, ev) = db("2099-05-15T18:00", 48);
        for (id, name) in [(3, "Ana"), (4, "Dev")] {
            c.execute(
                "INSERT INTO guests (id, name, token, feed_token) VALUES (?, ?, ?, ?)",
                params![id, name, new_token(), new_token()],
            )
            .unwrap();
            invite_in(&c, ev, id).unwrap();
        }
        let at: DateTime = "2099-05-01T12:00".parse().unwrap();
        let grace = jiff::SignedDuration::from_hours(1);
        let yes = |plus_ones, private| RsvpAnswer {
            response: "yes",
            plus_ones,
            plus_one_names: "",
            host_note: None,
            private,
        };
        set_rsvp(&mut c, ev, 2, &yes(1, false), at, grace).unwrap();
        set_rsvp(&mut c, ev, 3, &yes(0, true), at, grace).unwrap();
        let no = RsvpAnswer {
            response: "no",
            plus_ones: 0,
            plus_one_names: "",
            host_note: None,
            private: false,
        };
        set_rsvp(&mut c, ev, 4, &no, at, grace).unwrap();
        let rows = rsvps_for_event(&mut c, ev).unwrap();
        // Dev sees Ines (the host) and Ben by name, and Ben's plus-one and Ana as "more".
        assert_eq!(
            Going::from_rsvps(&rows, 4),
            Going {
                names: vec!["Ines".into(), "Ben".into()],
                more: 2
            }
        );
        // Ana sees herself, though she kept it private from everyone else.
        assert_eq!(
            Going::from_rsvps(&rows, 3),
            Going {
                names: vec!["you".into(), "Ines".into(), "Ben".into()],
                more: 1
            }
        );
        assert!(
            guest_invitation(&mut c, 3, ev)
                .unwrap()
                .unwrap()
                .rsvp_private
        );
        // Hosts still see it all.
        assert!(rows.iter().find(|r| r.guest.id == 3).unwrap().private);
    }

    #[test]
    fn bring_list_rules() {
        let (mut c, ev) = db("2099-05-15T18:00", 48);
        let add = |c: &mut Connection, who, what, bringing| {
            bring(c, ev, who, BringAction::Add { what, bringing }, now()).unwrap()
        };
        assert!(add(&mut c, 2, "Ice", false));
        assert!(add(&mut c, 2, "Chips", true));
        assert!(!add(&mut c, 2, "  ", true), "nothing to add");
        assert!(!add(&mut c, 99, "Cake", true), "not invited");
        let items = bring_items(&c, ev).unwrap();
        let (ice, chips) = (items[0].id, items[1].id);
        assert_eq!(items[1].bringer_name.as_deref(), Some("Ben"));
        assert!(bring(&mut c, ev, 1, BringAction::Claim(ice), now()).unwrap());
        assert!(
            !bring(&mut c, ev, 2, BringAction::Claim(ice), now()).unwrap(),
            "Ines has it"
        );
        assert!(
            !bring(&mut c, ev, 2, BringAction::Unclaim(ice), now()).unwrap(),
            "not Ben's to drop"
        );
        assert!(bring(&mut c, ev, 1, BringAction::Unclaim(ice), now()).unwrap());
        assert!(
            bring(&mut c, ev, 1, BringAction::Remove(chips), now()).unwrap(),
            "hosts can remove anything"
        );
        assert!(
            !bring(&mut c, ev, 2, BringAction::Remove(chips), now()).unwrap(),
            "already gone"
        );
        set_cancelled(&mut c, ev, true, "").unwrap();
        assert!(!add(&mut c, 2, "Cups", true), "cancelled");
    }

    #[test]
    fn seen_and_unseen() {
        let (mut c, ev) = db("2099-05-15T18:00", 48);
        comment_at(&mut c, ev, 1, "First", false, "2099-05-01T10:00");
        comment_at(&mut c, ev, 1, "Hosts only", true, "2099-05-01T10:30");
        comment_at(&mut c, ev, 2, "Mine", false, "2099-05-01T10:45");
        assert_eq!(
            unseen(&c, 2, &[ev]).unwrap()[&ev],
            (1, false),
            "never opened: Ines's public one"
        );
        let t = |s: &str| format!("{s}Z").parse::<Timestamp>().unwrap();
        assert_eq!(
            mark_seen(&mut c, 2, ev, t("2099-05-01T11:00")).unwrap(),
            None
        );
        assert_eq!(unseen(&c, 2, &[ev]).unwrap()[&ev], (0, false));
        comment_at(&mut c, ev, 1, "Second", false, "2099-05-01T12:00");
        let edit = EventEdit {
            location: Some("The park".into()),
            ..Default::default()
        };
        edit_event(&mut c, ev, &edit).unwrap();
        // Changes are stamped with the real clock; put this one in the test's time.
        c.execute(
            "UPDATE event_changes SET changed_at = TIMESTAMP '2099-05-01 12:30:00'",
            [],
        )
        .unwrap();
        assert_eq!(unseen(&c, 2, &[ev]).unwrap()[&ev], (1, true));
        assert_eq!(
            mark_seen(&mut c, 2, ev, t("2099-05-01T13:00")).unwrap(),
            Some(t("2099-05-01T11:00"))
        );
    }

    #[test]
    fn invite_the_guests_of_another_party_you_hosted() {
        let (mut c, ev) = db("2099-05-15T18:00", 48);
        c.execute(
            "INSERT INTO guests (id, name, email, token, feed_token) VALUES (3, 'Sam', 'sam@example.test', 'a', 'b')",
            [],
        )
        .unwrap();
        invite_in(&c, ev, 3).unwrap();
        c.execute(
            "UPDATE invitations SET response = 'no' WHERE guest_id = 3",
            [],
        )
        .unwrap();
        let new = NewEventRow {
            title: "Picnic",
            starts_at: "2099-06-01T12:00".parse().unwrap(),
            ends_at: None,
            location: "",
            description: "",
            plus_one_limit: 0,
            rsvp_by: None,
            host_ids: &[1],
            created_by: None,
        };
        let CreateEvent::Created(picnic) = create_event(&mut c, new).unwrap() else {
            panic!()
        };
        let at: DateTime = "2099-05-01T12:00".parse().unwrap();
        let hosted = hosted_parties(&c, 1, picnic.id).unwrap();
        assert_eq!(
            (hosted.len(), hosted[0].id, hosted[0].to_invite),
            (1, ev, 2)
        );
        assert!(matches!(
            host_invite_from(&mut c, picnic.id, 2, ev, false, at, false).unwrap(),
            HostInviteOutcome::NotHost
        ));
        let HostInviteOutcome::Done(done) =
            host_invite_from(&mut c, picnic.id, 1, ev, true, at, false).unwrap()
        else {
            panic!()
        };
        assert_eq!(
            done.iter()
                .map(|d| d.guest.name.as_str())
                .collect::<Vec<_>>(),
            vec!["Ben"],
            "only the yes"
        );
        assert_eq!(
            hosted_parties(&c, 1, picnic.id).unwrap()[0].to_invite,
            1,
            "Sam's left"
        );
    }

    #[test]
    fn inviting_someone_again_resends_if_they_havent_answered_in_a_while() {
        let (mut c, ev) = db("2099-05-15T18:00", 0);
        c.execute(
            "UPDATE invitations SET response = NULL WHERE guest_id = 2",
            [],
        )
        .unwrap();
        let at: DateTime = "2099-05-01T12:00".parse().unwrap();
        let ben = HostInviteRow {
            line: 1,
            name: None,
            email: "ben@example.test".into(),
        };
        let again = |c: &mut Connection, resend: bool| {
            let HostInviteOutcome::Done(done) =
                host_invite(c, ev, 1, std::slice::from_ref(&ben), at, resend).unwrap()
            else {
                panic!()
            };
            (done[0].already_invited, done[0].resent)
        };
        let sql = |c: &Connection, q: &str| c.execute(q, []).unwrap();
        assert_eq!(again(&mut c, true), (true, false), "invited just now");
        sql(
            &c,
            "UPDATE invitations SET invited_at = invited_at - INTERVAL 4 DAY WHERE guest_id = 2",
        );
        assert_eq!(
            again(&mut c, false),
            (true, false),
            "the site doesn't email"
        );
        assert_eq!(again(&mut c, true), (true, true), "4 days on, no answer");
        assert_eq!(again(&mut c, true), (true, false), "sent again just now");
        sql(
            &c,
            "UPDATE invitations SET resent_at = resent_at - INTERVAL 4 DAY WHERE guest_id = 2",
        );
        sql(&c, "UPDATE guests SET email_invites = false WHERE id = 2");
        assert_eq!(again(&mut c, true), (true, false), "invitation emails off");
        sql(&c, "UPDATE guests SET email_invites = true WHERE id = 2");
        sql(
            &c,
            "UPDATE invitations SET response = 'no' WHERE guest_id = 2",
        );
        assert_eq!(again(&mut c, true), (true, false), "they answered");
        sql(
            &c,
            "UPDATE invitations SET response = NULL WHERE guest_id = 2",
        );
        assert_eq!(
            again(&mut c, true),
            (true, true),
            "4 days after the last resend"
        );
        let ines = HostInviteRow {
            line: 1,
            name: None,
            email: "ines@example.test".into(),
        };
        sql(
            &c,
            "UPDATE invitations SET invited_at = invited_at - INTERVAL 4 DAY WHERE guest_id = 1",
        );
        let HostInviteOutcome::Done(done) = host_invite(&mut c, ev, 1, &[ines], at, true).unwrap()
        else {
            panic!()
        };
        assert!(!done[0].resent, "a host isn't sent their own invitation");
    }

    #[test]
    fn feed_leaves_out_your_own_comments() {
        let (mut c, ev) = db("2099-05-15T18:00", 48);
        comment_at(&mut c, ev, 1, "From Ines", false, "2099-05-01T10:00");
        comment_at(&mut c, ev, 2, "From Ben", false, "2099-05-01T11:00");
        let feed: Vec<String> = feed_comments(&mut c, 2, 10)
            .unwrap()
            .into_iter()
            .map(|f| f.comment.content)
            .collect();
        assert_eq!(feed, vec!["From Ines"]);
    }

    #[test]
    fn a_private_question_gets_a_private_answer() {
        let (mut c, ev) = db("2099-05-15T18:00", 48);
        c.execute(
            "INSERT INTO guests (id, name, token, feed_token) VALUES (3, 'Ana', ?, ?)",
            params![new_token(), new_token()],
        )
        .unwrap();
        invite_in(&c, ev, 3).unwrap();
        let at = now();
        let CommentAdded::Added { id: q, .. } = add_comment(
            &mut c,
            ev,
            2,
            NewComment {
                content: "Is there parking?",
                private: true,
                announce: false,
                parent: None,
            },
            at,
        )
        .unwrap() else {
            panic!()
        };
        // Ines (host) answers in the thread: private, like the question; not an announcement.
        let answer = add_comment(
            &mut c,
            ev,
            1,
            NewComment {
                content: "Out back",
                private: false,
                announce: true,
                parent: Some(q),
            },
            at,
        )
        .unwrap();
        assert!(matches!(
            answer,
            CommentAdded::Added {
                announcement: false,
                ..
            }
        ));
        let CommentAdded::Added { id: a, .. } = answer else {
            panic!()
        };
        // A reply to the reply joins the same thread.
        let CommentAdded::Added { id: thanks, .. } = add_comment(
            &mut c,
            ev,
            2,
            NewComment {
                content: "Thanks",
                private: false,
                announce: false,
                parent: Some(a),
            },
            at,
        )
        .unwrap() else {
            panic!()
        };
        let seen = |c: &mut Connection, who| -> Vec<(String, Option<i64>, bool)> {
            comments_visible_to(c, who, &[ev])
                .unwrap()
                .into_iter()
                .map(|x| (x.content, x.parent_id, x.private))
                .collect()
        };
        let thread = vec![
            ("Is there parking?".to_string(), None, true),
            ("Out back".into(), Some(q), true),
            ("Thanks".into(), Some(q), true),
        ];
        assert_eq!(seen(&mut c, 2), thread, "Ben sees the host's answer");
        let emailed = |c: &Connection, reply| -> Vec<String> {
            reply_recipients(c, reply)
                .unwrap()
                .unwrap()
                .1
                .into_iter()
                .map(|g| g.guest.name)
                .collect()
        };
        assert_eq!(
            emailed(&c, a),
            vec!["Ben"],
            "the answer goes to whoever asked"
        );
        assert_eq!(
            emailed(&c, thanks),
            vec!["Ines"],
            "and his thanks to the host who answered"
        );
        assert!(reply_recipients(&c, q).unwrap().is_none(), "not a reply");
        c.execute("UPDATE guests SET email_replies = false WHERE id = 2", [])
            .unwrap();
        assert!(emailed(&c, a).is_empty(), "Ben turned reply emails off");
        c.execute("UPDATE guests SET email_replies = true WHERE id = 2", [])
            .unwrap();
        c.execute("UPDATE guests SET email_replies = true WHERE id = 2", [])
            .unwrap();
        assert_eq!(seen(&mut c, 1), thread);
        assert!(seen(&mut c, 3).is_empty(), "Ana sees none of it");
        assert_eq!(
            add_comment(
                &mut c,
                ev,
                3,
                NewComment {
                    content: "Me too",
                    private: false,
                    announce: false,
                    parent: Some(q)
                },
                at
            )
            .unwrap(),
            CommentAdded::NoSuchComment
        );
        assert_eq!(
            unseen(&c, 2, &[ev]).unwrap()[&ev].0,
            1,
            "the answer counts as new for Ben"
        );
        assert_eq!(feed_comments(&mut c, 2, 10).unwrap().len(), 1);
        // Public threads take anyone's replies; a comment on another party can't be replied to here.
        let CommentAdded::Added { id: open, .. } = add_comment(
            &mut c,
            ev,
            1,
            NewComment {
                content: "Bring chairs?",
                private: false,
                announce: false,
                parent: None,
            },
            at,
        )
        .unwrap() else {
            panic!()
        };
        assert!(matches!(
            add_comment(
                &mut c,
                ev,
                3,
                NewComment {
                    content: "I've got two",
                    private: false,
                    announce: false,
                    parent: Some(open)
                },
                at
            )
            .unwrap(),
            CommentAdded::Added { .. }
        ));
        assert_eq!(
            add_comment(
                &mut c,
                ev,
                3,
                NewComment {
                    content: "Hm",
                    private: false,
                    announce: false,
                    parent: Some(thanks + 1000)
                },
                at
            )
            .unwrap(),
            CommentAdded::NoSuchComment
        );
        // One email per thread until he looks at the party again.
        note_reply_mails(&c, q, &[2], at).unwrap();
        assert!(emailed(&c, a).is_empty(), "already told about this thread");
        mark_seen(
            &mut c,
            2,
            ev,
            at.checked_add(jiff::SignedDuration::from_secs(60)).unwrap(),
        )
        .unwrap();
        assert_eq!(
            emailed(&c, a),
            vec!["Ben"],
            "he looked, so the next reply emails again"
        );
    }

    #[test]
    fn wrong_passwords_lock_for_a_while() {
        let (c, _) = db("2099-05-15T18:00", 48);
        c.execute(
            "UPDATE guests SET email = 'ben@example.test' WHERE id = 2",
            [],
        )
        .unwrap();
        let at = now();
        let login = |when| {
            password_login(&c, " BEN@example.test ", when)
                .unwrap()
                .unwrap()
        };
        assert_eq!(login(at).hash, None, "no password yet");
        assert!(!has_password(&c, 2).unwrap());
        set_password(&c, 2, Some("$argon2id$x")).unwrap();
        assert!(has_password(&c, 2).unwrap());
        assert_eq!(login(at).guest_id, 2);
        for _ in 0..crate::password::TRIES {
            assert!(!login(at).locked);
            password_failed(&c, 2, at).unwrap();
        }
        assert!(login(at).locked, "ten wrong in a row");
        let later = at.checked_add(crate::password::LOCK_FOR).unwrap();
        assert!(!login(later).locked, "and it wears off");
        password_failed(&c, 2, later).unwrap();
        assert!(!login(later).locked, "a stale streak starts over at one");
        password_worked(&c, 2).unwrap();
        set_password(&c, 2, None).unwrap();
        assert_eq!(login(at).hash, None);
        assert!(
            password_login(&c, "nobody@example.test", at)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn the_secret_code_lasts_until_the_party_ends() {
        let (c, ev) = db("2099-05-15T18:00", 48);
        assert_eq!(event_secret(&c, ev).unwrap(), DoorCode::default());
        set_event_secret(&c, ev, "  Buzz 4B  ", true).unwrap();
        assert_eq!(
            event_secret(&c, ev).unwrap(),
            DoorCode {
                code: "Buzz 4B".into(),
                none_needed: false
            },
            "a code wins"
        );
        set_event_secret(&c, ev, " ", true).unwrap();
        assert_eq!(
            event_secret(&c, ev).unwrap(),
            DoorCode {
                code: String::new(),
                none_needed: true
            }
        );
        let mut e = get_event(&c, ev).unwrap().unwrap();
        assert_eq!(
            e.secret_until(),
            "2099-05-16T06:00".parse().unwrap(),
            "no end time: 12 hours after the start"
        );
        e.ends_at = Some("2099-05-15T23:00".parse().unwrap());
        assert_eq!(e.secret_until(), "2099-05-15T23:00".parse().unwrap());
    }

    #[test]
    fn only_the_author_edits_a_comment() {
        let (mut c, ev) = db("2099-05-15T18:00", 48);
        let CommentAdded::Added { id, .. } = add_comment(
            &mut c,
            ev,
            2,
            NewComment {
                content: "Bringing chips",
                private: true,
                ..Default::default()
            },
            now(),
        )
        .unwrap() else {
            panic!()
        };
        assert!(
            !edit_comment(&c, id, 1, "Hacked", now()).unwrap(),
            "not even a host edits someone else's"
        );
        assert!(edit_comment(&c, id, 2, "Bringing chips and salsa", now()).unwrap());
        let mine = own_comment(&c, id, 2).unwrap().unwrap();
        assert_eq!(mine.content, "Bringing chips and salsa");
        assert!(mine.private, "still private");
        assert!(mine.edited_at.is_some());
        assert!(own_comment(&c, id, 1).unwrap().is_none());
    }

    #[test]
    fn only_the_author_deletes_a_comment_and_can_undo_it() {
        let (mut c, ev) = db("2099-05-15T18:00", 48);
        let CommentAdded::Added { id, .. } = add_comment(
            &mut c,
            ev,
            2,
            NewComment {
                content: "Bringing chips",
                ..Default::default()
            },
            now(),
        )
        .unwrap() else {
            panic!()
        };
        assert!(
            !delete_comment(&c, ev, id, 1, now()).unwrap(),
            "not even a host deletes someone else's"
        );
        assert!(
            !delete_comment(&c, ev + 1, id, 2, now()).unwrap(),
            "only on its party"
        );
        assert!(delete_comment(&c, ev, id, 2, now()).unwrap());
        assert!(
            !delete_comment(&c, ev, id, 2, now()).unwrap(),
            "already gone"
        );
        // Still there for the page (to hold its replies' place), marked.
        let seen = comments_visible_to(&mut c, 1, &[ev]).unwrap();
        assert!(seen.iter().any(|x| x.id == id && x.deleted));
        // Gone from the feed, unread counts and editing.
        assert!(feed_comments(&mut c, 1, 50).unwrap().is_empty());
        assert_eq!(unseen(&c, 1, &[ev]).unwrap()[&ev].0, 0);
        assert!(own_comment(&c, id, 2).unwrap().is_none());
        assert!(!edit_comment(&c, id, 2, "Changed", now()).unwrap());
        // Undo: back as it was.
        assert!(!restore_comment(&c, ev, id, 1).unwrap(), "only its author");
        assert!(restore_comment(&c, ev, id, 2).unwrap());
        assert!(!restore_comment(&c, ev, id, 2).unwrap(), "not deleted now");
        let back = own_comment(&c, id, 2).unwrap().unwrap();
        assert_eq!(
            (back.content.as_str(), back.deleted),
            ("Bringing chips", false)
        );
        assert_eq!(feed_comments(&mut c, 1, 50).unwrap().len(), 1);
    }

    #[test]
    fn a_deleted_announcement_leaves_the_calendar() {
        let (mut c, ev) = db("2099-05-15T18:00", 48);
        let CommentAdded::Added { id, announcement } = add_comment(
            &mut c,
            ev,
            1,
            NewComment {
                content: "Moved inside: rain",
                announce: true,
                ..Default::default()
            },
            now(),
        )
        .unwrap() else {
            panic!()
        };
        assert!(announcement);
        assert_eq!(announcements(&c, &[ev]).unwrap().len(), 1);
        assert!(delete_comment(&c, ev, id, 1, now()).unwrap());
        assert!(announcements(&c, &[ev]).unwrap().is_empty());
    }

    fn comment_at(c: &mut Connection, ev: i64, guest: i64, text: &str, private: bool, at: &str) {
        let at: Timestamp = format!("{at}Z").parse().unwrap();
        assert!(matches!(
            add_comment(
                c,
                ev,
                guest,
                NewComment {
                    content: text,
                    private,
                    announce: false,
                    parent: None
                },
                at
            )
            .unwrap(),
            CommentAdded::Added { .. }
        ));
    }

    fn digests(c: &mut Connection, at: &str) -> Vec<(String, &'static str, Vec<String>)> {
        let at: Timestamp = format!("{at}Z").parse().unwrap();
        take_due_digests(c, at, &TimeZone::UTC)
            .unwrap()
            .into_iter()
            .map(|(g, p, cs)| {
                (
                    g.name,
                    p,
                    cs.into_iter()
                        .map(|c| format!("{}: {}", c.author, c.content))
                        .collect(),
                )
            })
            .collect()
    }

    #[test]
    fn daily_digest_has_the_days_comments_others_wrote() {
        let (mut c, ev) = db("2099-05-15T18:00", 48);
        let mut p = email_prefs(&c, 2).unwrap();
        p.digest = "daily".into();
        set_email_prefs(&c, 2, &p).unwrap();
        comment_at(&mut c, ev, 1, "Bring chairs?", false, "2099-05-01T10:00");
        comment_at(&mut c, ev, 2, "Will do", false, "2099-05-01T11:00");
        comment_at(&mut c, ev, 1, "Note to self", true, "2099-05-01T12:00");
        assert!(
            digests(&mut c, "2099-05-02T07:00").is_empty(),
            "not before 8am"
        );
        let d = digests(&mut c, "2099-05-02T08:00");
        assert_eq!(
            d,
            vec![("Ben".into(), "daily", vec!["Ines: Bring chairs?".into()])],
            "not his own comment, nor Ines's private one"
        );
        assert!(digests(&mut c, "2099-05-02T20:00").is_empty(), "once a day");
        assert!(
            digests(&mut c, "2099-05-03T09:00").is_empty(),
            "nothing new, no email"
        );
        comment_at(
            &mut c,
            ev,
            1,
            "Parking's out back",
            false,
            "2099-05-03T12:00",
        );
        assert!(
            digests(&mut c, "2099-05-03T13:00").is_empty(),
            "already done today"
        );
        assert_eq!(
            digests(&mut c, "2099-05-04T08:30")[0].2,
            vec!["Ines: Parking's out back".to_string()]
        );
    }

    #[test]
    fn weekly_digest_goes_on_mondays_and_hosts_see_private_comments() {
        let (mut c, ev) = db("2099-05-15T18:00", 48);
        let mut p = email_prefs(&c, 1).unwrap();
        p.digest = "weekly".into();
        set_email_prefs(&c, 1, &p).unwrap();
        comment_at(
            &mut c,
            ev,
            2,
            "I'm allergic to nuts",
            true,
            "2099-05-01T10:00",
        );
        // 2099-05-04 is a Monday.
        assert!(digests(&mut c, "2099-05-03T09:00").is_empty(), "Sunday");
        assert_eq!(
            digests(&mut c, "2099-05-04T09:00")[0].2,
            vec!["Ben: I'm allergic to nuts".to_string()]
        );
        comment_at(&mut c, ev, 2, "Running late", false, "2099-05-05T10:00");
        assert!(
            digests(&mut c, "2099-05-08T09:00").is_empty(),
            "a week apart"
        );
        assert_eq!(digests(&mut c, "2099-05-11T09:00")[0].1, "weekly");
        // Switching off and on again doesn't send a backlog.
        comment_at(&mut c, ev, 2, "Old news", false, "2099-05-12T10:00");
        set_email_prefs(
            &c,
            1,
            &EmailPrefs {
                digest: "off".into(),
                ..p.clone()
            },
        )
        .unwrap();
        set_email_prefs(
            &c,
            1,
            &EmailPrefs {
                digest: "daily".into(),
                ..p
            },
        )
        .unwrap();
        comment_at(&mut c, ev, 2, "Fresh", false, "2099-05-30T10:00");
        assert_eq!(
            digests(&mut c, "2099-05-30T12:00")[0].2,
            vec!["Ben: Fresh".to_string()]
        );
    }

    #[test]
    fn no_reminder_right_after_answering() {
        let (mut c, _) = db("2099-05-15T18:00", 48);
        c.execute(
            "UPDATE invitations SET responded_at = CAST(now() AS TIMESTAMPTZ) WHERE guest_id = 2",
            [],
        )
        .unwrap();
        assert!(
            due(&mut c, "2099-05-14T19:00").is_empty(),
            "Ben just said yes"
        );
        c.execute(
            "UPDATE invitations SET responded_at = CAST(CAST(now() AS TIMESTAMP) - INTERVAL 13 HOUR AS TIMESTAMPTZ) \
             WHERE guest_id = 2",
            [],
        )
        .unwrap();
        assert_eq!(due(&mut c, "2099-05-14T19:00"), vec!["Ben"]);
    }

    fn take_due_now(c: &mut Connection) -> Vec<(EventChange, Event, Option<i64>)> {
        c.execute(
            "UPDATE change_mail SET due_at = due_at - INTERVAL 1 HOUR",
            [],
        )
        .unwrap();
        take_due_change_mail(c).unwrap()
    }

    fn move_to(c: &mut Connection, ev: i64, place: &str) {
        let edit = EventEdit {
            location: Some(place.into()),
            ..Default::default()
        };
        let EditOutcome::Edited(_, Some(change)) = edit_event(c, ev, &edit).unwrap() else {
            panic!("no change")
        };
        queue_change_mail(c, &change, Some(1)).unwrap();
    }

    #[test]
    fn a_burst_of_edits_is_one_email() {
        let (mut c, ev) = db("2099-05-15T18:00", 48);
        move_to(&mut c, ev, "The park");
        move_to(&mut c, ev, "Ines's backyard");
        assert!(
            take_due_change_mail(&mut c).unwrap().is_empty(),
            "still waiting"
        );
        let due = take_due_now(&mut c);
        assert_eq!(due.len(), 1);
        assert_eq!(
            due[0].0.before.location.as_deref(),
            Some("Ines's"),
            "from before the first edit"
        );
        assert_eq!(due[0].1.location, "Ines's backyard");
        assert!(take_due_now(&mut c).is_empty(), "sent once");

        // Moved and moved back: nothing to say.
        move_to(&mut c, ev, "The park");
        move_to(&mut c, ev, "Ines's backyard");
        assert!(take_due_now(&mut c).is_empty());

        // Cancelled while waiting: the cancellation says it all.
        move_to(&mut c, ev, "The park");
        set_cancelled(&mut c, ev, true, "").unwrap();
        assert!(take_due_now(&mut c).is_empty());
    }
}

#[cfg(test)]
mod session_tests {
    use super::*;

    fn db() -> Connection {
        let mut c = Connection::open_in_memory().unwrap();
        init(&mut c).unwrap();
        let CreateGuest::Created(_) =
            create_guest(&mut c, "Kenji", Some("kenji@example.test")).unwrap()
        else {
            panic!()
        };
        c
    }

    fn link(c: &Connection) -> (i64, String) {
        c.query_row("SELECT id, token FROM guests", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap()
    }

    fn age_link(c: &Connection, days: i64) {
        c.execute(
            &format!(
                "UPDATE guests SET token_issued_at = token_issued_at - INTERVAL {days} DAY, \
                 token_used_at = token_used_at - INTERVAL {days} DAY"
            ),
            [],
        )
        .unwrap();
    }

    #[test]
    fn sessions_sign_in_and_out() {
        let mut c = db();
        let (id, token) = link(&c);
        let a = create_session(&c, id).unwrap();
        let b = create_session(&c, id).unwrap();
        assert_eq!(guest_by_session(&mut c, &a).unwrap().unwrap().id, id);
        assert!(
            guest_by_session(&mut c, &token).unwrap().is_none(),
            "the link isn't a session"
        );
        end_session(&c, &a).unwrap();
        assert!(guest_by_session(&mut c, &a).unwrap().is_none());
        assert!(
            guest_by_session(&mut c, &b).unwrap().is_some(),
            "other browsers stay signed in"
        );

        // A new link signs out everywhere; the admin can choose not to.
        rotate_token(&mut c, id, false, true).unwrap();
        assert!(guest_by_session(&mut c, &b).unwrap().is_some());
        rotate_token(&mut c, id, false, false).unwrap();
        assert!(guest_by_session(&mut c, &b).unwrap().is_none());
        let d = create_session(&c, id).unwrap();
        assert!(matches!(
            self_rotate(&mut c, id, Rotate::Link).unwrap(),
            Some(SelfRotate::Done(_))
        ));
        assert!(guest_by_session(&mut c, &d).unwrap().is_none());
    }

    #[test]
    fn idle_sessions_end() {
        let mut c = db();
        let (id, _) = link(&c);
        let s = create_session(&c, id).unwrap();
        c.execute(
            "UPDATE sessions SET last_used_at = last_used_at - INTERVAL 181 DAY",
            [],
        )
        .unwrap();
        assert!(guest_by_session(&mut c, &s).unwrap().is_none());
        let s = create_session(&c, id).unwrap();
        c.execute(
            "UPDATE sessions SET last_used_at = last_used_at - INTERVAL 179 DAY",
            [],
        )
        .unwrap();
        assert!(
            guest_by_session(&mut c, &s).unwrap().is_some(),
            "used in time"
        );
        c.execute(
            "UPDATE sessions SET last_used_at = last_used_at - INTERVAL 2 DAY WHERE token = ?",
            [&s],
        )
        .unwrap();
        assert!(
            guest_by_session(&mut c, &s).unwrap().is_some(),
            "and using it renewed it"
        );
    }

    #[test]
    fn using_a_link_keeps_it_working() {
        let c = db();
        let (id, _) = link(&c);
        age_link(&c, 100);
        assert!(
            !link_works(&c, id, Some(90)).unwrap(),
            "issued 100 days ago, never used"
        );
        link_used(&c, id).unwrap();
        assert!(link_works(&c, id, Some(90)).unwrap(), "used just now");
        c.execute(
            "UPDATE guests SET token_used_at = token_used_at - INTERVAL 91 DAY",
            [],
        )
        .unwrap();
        assert!(!link_works(&c, id, Some(90)).unwrap(), "unused for 91 days");
    }

    #[test]
    fn several_sign_in_emails_all_work_until_one_is_used() {
        let mut c = db();
        let (a, b) = {
            let (_, a) = request_sign_in(&mut c, "kenji@example.test")
                .unwrap()
                .unwrap();
            c.execute("UPDATE guests SET sign_in_requested_at = NULL", [])
                .unwrap();
            let (_, b) = request_sign_in(&mut c, "kenji@example.test")
                .unwrap()
                .unwrap();
            (a, b)
        };
        assert!(
            sign_in_link(&c, &a).unwrap().is_some(),
            "the first email still works"
        );
        c.execute(
            "UPDATE sign_in_links SET created_at = created_at - INTERVAL 71 HOUR",
            [],
        )
        .unwrap();
        assert!(sign_in_link(&c, &b).unwrap().is_some(), "within 3 days");
        assert!(use_sign_in_link(&mut c, &b).unwrap().is_some());
        assert!(
            sign_in_link(&c, &a).unwrap().is_none(),
            "using one spends the rest"
        );
    }

    #[test]
    fn links_expire_when_set() {
        let mut c = db();
        let (id, _) = link(&c);
        assert!(link_works(&c, id, Some(7)).unwrap());
        age_link(&c, 8);
        assert!(!link_works(&c, id, Some(7)).unwrap());
        assert!(
            link_works(&c, id, None).unwrap(),
            "permanent without the setting"
        );
        rotate_token(&mut c, id, false, true).unwrap();
        assert!(
            link_works(&c, id, Some(7)).unwrap(),
            "a new link starts afresh"
        );
    }

    #[test]
    fn old_cookies_become_sessions_while_the_link_works() {
        let mut c = db();
        let (id, token) = link(&c);
        let session = upgrade_legacy_cookie(&mut c, &token, Some(7))
            .unwrap()
            .expect("upgraded");
        assert_eq!(guest_by_session(&mut c, &session).unwrap().unwrap().id, id);
        assert!(
            upgrade_legacy_cookie(&mut c, &session, Some(7))
                .unwrap()
                .is_none(),
            "already a session"
        );
        assert!(
            upgrade_legacy_cookie(&mut c, "nope", Some(7))
                .unwrap()
                .is_none()
        );
        age_link(&c, 8);
        assert!(
            upgrade_legacy_cookie(&mut c, &token, Some(7))
                .unwrap()
                .is_none(),
            "an expired link can't sign in"
        );
        assert!(
            upgrade_legacy_cookie(&mut c, &token, None)
                .unwrap()
                .is_some()
        );
    }
}

// ---- passkeys ----------------------------------------------------------------

/// How long a passkey ceremony has to finish, and how many may be waiting
/// at once (signing in needs no account, so this bounds what strangers can
/// make the site store).
pub const PASSKEY_CHALLENGE_LIFE: jiff::SignedDuration = jiff::SignedDuration::from_mins(5);
const PASSKEY_CHALLENGES_MAX: i64 = 1000;
/// The most passkeys one guest can have.
pub const PASSKEYS_MAX: i64 = 20;

/// The random ID a guest's passkeys are filed under on their devices.
pub fn passkey_handle(c: &Connection, guest_id: i64) -> anyhow::Result<String> {
    let existing: Option<String> = c
        .query_row(
            "SELECT passkey_handle FROM guests WHERE id = ?",
            [guest_id],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    if let Some(h) = existing {
        return Ok(h);
    }
    let mut raw = [0u8; 16];
    getrandom::fill(&mut raw).expect("OS random number generator unavailable");
    let handle = crate::passkey::b64url(&raw);
    c.execute(
        "UPDATE guests SET passkey_handle = ? WHERE id = ?",
        params![handle, guest_id],
    )?;
    Ok(handle)
}

/// Starts a ceremony: a fresh challenge, returned with its ID. `None` when
/// too many are already waiting.
pub fn new_passkey_challenge(
    c: &Connection,
    guest_id: Option<i64>,
) -> anyhow::Result<Option<(String, Vec<u8>)>> {
    let now = crate::clock::now();
    let cutoff = utc_civil(now.checked_sub(PASSKEY_CHALLENGE_LIFE)?).to_string();
    c.execute(
        "DELETE FROM passkey_challenges WHERE created_at < CAST(? AS TIMESTAMP)",
        [&cutoff],
    )?;
    let waiting: i64 = c.query_row("SELECT count(*) FROM passkey_challenges", [], |r| r.get(0))?;
    if waiting >= PASSKEY_CHALLENGES_MAX {
        return Ok(None);
    }
    let mut challenge = [0u8; 32];
    getrandom::fill(&mut challenge).expect("OS random number generator unavailable");
    let id = new_token();
    c.execute(
        "INSERT INTO passkey_challenges (id, guest_id, challenge, created_at) VALUES (?, ?, ?, CAST(? AS TIMESTAMP))",
        params![id, guest_id, crate::passkey::b64url(&challenge), utc_civil(now).to_string()],
    )?;
    Ok(Some((id, challenge.to_vec())))
}

/// Uses up a ceremony's challenge: (who started it, the challenge), if it
/// exists and is still fresh.
pub fn take_passkey_challenge(
    c: &Connection,
    id: &str,
) -> anyhow::Result<Option<(Option<i64>, Vec<u8>)>> {
    let cutoff = utc_civil(crate::clock::now().checked_sub(PASSKEY_CHALLENGE_LIFE)?).to_string();
    let row: Option<(Option<i64>, String, bool)> = c
        .query_row(
            "SELECT guest_id, challenge, created_at >= CAST(? AS TIMESTAMP) FROM passkey_challenges WHERE id = ?",
            params![cutoff, id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    // Gone either way; only one taker gets it.
    if c.execute("DELETE FROM passkey_challenges WHERE id = ?", [id])? == 0 {
        return Ok(None);
    }
    Ok(row
        .filter(|r| r.2)
        .and_then(|(g, ch, _)| crate::passkey::from_b64url(&ch).map(|ch| (g, ch))))
}

/// A guest's passkey, as /me lists it.
#[derive(Debug, Clone, Serialize)]
pub struct PasskeyInfo {
    pub id: i64,
    pub name: String,
    pub created_at: Timestamp,
    pub last_used_at: Option<Timestamp>,
}

pub enum AddPasskey {
    Added,
    /// This device's passkey is already saved.
    Duplicate,
    TooMany,
}

pub fn add_passkey(
    c: &mut Connection,
    guest_id: i64,
    key: &crate::passkey::NewPasskey,
    name: &str,
) -> anyhow::Result<AddPasskey> {
    let t = c.transaction()?;
    let id = crate::passkey::b64url(&key.credential_id);
    let exists: bool = t.query_row(
        "SELECT count(*) > 0 FROM passkeys WHERE credential_id = ?",
        [&id],
        |r| r.get(0),
    )?;
    if exists {
        return Ok(AddPasskey::Duplicate);
    }
    let count: i64 = t.query_row(
        "SELECT count(*) FROM passkeys WHERE guest_id = ?",
        [guest_id],
        |r| r.get(0),
    )?;
    if count >= PASSKEYS_MAX {
        return Ok(AddPasskey::TooMany);
    }
    t.execute(
        "INSERT INTO passkeys (guest_id, credential_id, public_key, sign_count, name, created_at) \
         VALUES (?, ?, ?, ?, ?, CAST(? AS TIMESTAMP))",
        params![
            guest_id,
            id,
            crate::passkey::b64url(&key.public_key),
            key.sign_count as i64,
            name,
            utc_civil(crate::clock::now()).to_string()
        ],
    )?;
    t.commit()?;
    Ok(AddPasskey::Added)
}

/// A stored passkey, to check a sign-in against.
pub struct StoredPasskey {
    pub id: i64,
    pub guest_id: i64,
    pub public_key: Vec<u8>,
    pub sign_count: u32,
}

pub fn passkey_by_credential(
    c: &Connection,
    credential_id: &[u8],
) -> anyhow::Result<Option<StoredPasskey>> {
    let row: Option<(i64, i64, String, i64)> = c
        .query_row(
            "SELECT id, guest_id, public_key, sign_count FROM passkeys WHERE credential_id = ?",
            [crate::passkey::b64url(credential_id)],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    Ok(row.and_then(|(id, guest_id, key, count)| {
        Some(StoredPasskey {
            id,
            guest_id,
            public_key: crate::passkey::from_b64url(&key)?,
            sign_count: u32::try_from(count).unwrap_or(0),
        })
    }))
}

/// Notes a sign-in with a passkey: its new signature count.
pub fn passkey_used(c: &Connection, id: i64, sign_count: u32) -> anyhow::Result<()> {
    c.execute(
        "UPDATE passkeys SET sign_count = ?, last_used_at = CAST(? AS TIMESTAMP) WHERE id = ?",
        params![
            sign_count as i64,
            utc_civil(crate::clock::now()).to_string(),
            id
        ],
    )?;
    Ok(())
}

pub fn passkeys_for(c: &Connection, guest_id: i64) -> anyhow::Result<Vec<PasskeyInfo>> {
    let mut stmt = c.prepare(&format!(
        "SELECT id, name, strftime(created_at, {SQL_ISO}), strftime(last_used_at, {SQL_ISO}) \
         FROM passkeys WHERE guest_id = ? ORDER BY id"
    ))?;
    let ts = |d: Option<DateTime>| {
        d.and_then(|d| d.to_zoned_datetime(TimeZone::UTC).ok())
            .map(|z| z.timestamp())
    };
    let rows = stmt.query_map([guest_id], |r| {
        Ok(PasskeyInfo {
            id: r.get(0)?,
            name: r.get(1)?,
            created_at: ts(parse_datetime(r, 2)?).unwrap_or(Timestamp::UNIX_EPOCH),
            last_used_at: ts(parse_datetime(r, 3)?),
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// The credential IDs a guest already has, so a device doesn't save a second.
pub fn passkey_credentials(c: &Connection, guest_id: i64) -> anyhow::Result<Vec<String>> {
    let mut stmt =
        c.prepare("SELECT credential_id FROM passkeys WHERE guest_id = ? ORDER BY id")?;
    let rows = stmt.query_map([guest_id], |r| r.get(0))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

pub fn delete_passkey(c: &Connection, guest_id: i64, id: i64) -> anyhow::Result<bool> {
    Ok(c.execute(
        "DELETE FROM passkeys WHERE id = ? AND guest_id = ?",
        [id, guest_id],
    )? == 1)
}

// Uses passkey.rs's test device, which the browser demo leaves out.
#[cfg(all(test, not(browser)))]
mod passkey_tests {
    use super::*;
    use crate::passkey::{RelyingParty, tests::Device, verify_assertion, verify_registration};

    #[test]
    fn a_passkey_from_start_to_lost_phone() {
        let mut c = Connection::open_in_memory().unwrap();
        init(&mut c).unwrap();
        let CreateGuest::Created(g) =
            create_guest(&mut c, "Rosa", Some("rosa@example.test")).unwrap()
        else {
            panic!()
        };
        let handle = passkey_handle(&c, g.id).unwrap();
        assert_eq!(passkey_handle(&c, g.id).unwrap(), handle, "stable");
        let rp = RelyingParty::from_public_url("https://party.example", "P").unwrap();
        let mut d = Device::new();

        let (id, challenge) = new_passkey_challenge(&c, Some(g.id)).unwrap().unwrap();
        let (client, obj) = d.register(&rp, &challenge);
        let key = verify_registration(&rp, &challenge, &client, &obj).unwrap();
        assert_eq!(
            take_passkey_challenge(&c, &id).unwrap(),
            Some((Some(g.id), challenge.clone()))
        );
        assert_eq!(take_passkey_challenge(&c, &id).unwrap(), None, "used once");
        assert!(matches!(
            add_passkey(&mut c, g.id, &key, "phone").unwrap(),
            AddPasskey::Added
        ));
        assert!(matches!(
            add_passkey(&mut c, g.id, &key, "phone").unwrap(),
            AddPasskey::Duplicate
        ));
        assert_eq!(
            passkey_credentials(&c, g.id).unwrap(),
            vec![crate::passkey::b64url(&d.credential_id)]
        );

        let (id, challenge) = new_passkey_challenge(&c, None).unwrap().unwrap();
        let (client, auth, sig) = d.sign_in(&rp, &challenge);
        let (_, ch) = take_passkey_challenge(&c, &id).unwrap().unwrap();
        let stored = passkey_by_credential(&c, &d.credential_id)
            .unwrap()
            .unwrap();
        assert_eq!(stored.guest_id, g.id);
        let count = verify_assertion(
            &rp,
            &ch,
            &client,
            &auth,
            &sig,
            &stored.public_key,
            stored.sign_count,
        )
        .unwrap();
        passkey_used(&c, stored.id, count).unwrap();
        assert!(passkeys_for(&c, g.id).unwrap()[0].last_used_at.is_some());

        // Lost phone: a new link signs out everywhere and forgets passkeys.
        self_rotate(&mut c, g.id, Rotate::Link).unwrap();
        assert!(
            passkey_by_credential(&c, &d.credential_id)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn stale_challenges_dont_count() {
        let c = Connection::open_in_memory().unwrap();
        let mut c = c;
        init(&mut c).unwrap();
        let (id, _) = new_passkey_challenge(&c, None).unwrap().unwrap();
        c.execute(
            "UPDATE passkey_challenges SET created_at = created_at - INTERVAL 6 MINUTE",
            [],
        )
        .unwrap();
        assert_eq!(take_passkey_challenge(&c, &id).unwrap(), None);
    }
}
