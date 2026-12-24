//! Telling guests about their parties, by email (when the site has outgoing
//! email) and in browsers they turned notifications on in (Web Push, see
//! push.rs): invitations, announcements, changes of time or place,
//! cancellations, replies, the day-before reminder, and a note when a host
//! invites someone you asked for. Guests choose each kind for each on
//! "Your link and settings"; with both off nothing here does anything, and
//! the feed and calendar stay the way to keep up.
//!
//! Everything is fire-and-forget: the request that caused a notification
//! doesn't wait for it, and a failure is logged, not shown.

use std::time::Duration;

use crate::{
    data,
    push::{self, Message},
    state::AppState,
    web,
};

/// How often the reminder loop looks for parties starting within a day.
/// Short, so a simulated clock that jumps ahead still gets its reminders.
const REMINDER_CHECK: Duration = Duration::from_secs(60);

struct Mail {
    to: String,
    subject: String,
    body: String,
}

fn send_later(state: &AppState, mails: Vec<Mail>) {
    let Some(mailer) = state.mailer.clone() else {
        return;
    };
    if mails.is_empty() {
        return;
    }
    tokio::spawn(async move {
        for m in mails {
            if let Err(e) = mailer.send(&m.to, &m.subject, m.body).await {
                tracing::error!("couldn't send \"{}\": {e:#}", m.subject);
            }
        }
    });
}

/// A browser notification for a guest.
struct Push {
    guest_id: i64,
    msg: Message,
}

/// Sends browser notifications to every browser each guest turned them on
/// in, forgetting any a push service says are gone.
fn push_later(state: &AppState, pushes: Vec<Push>) {
    let Some(vapid) = state.push.clone() else {
        return;
    };
    if pushes.is_empty() {
        return;
    }
    let state = state.clone();
    tokio::spawn(async move {
        let ids: Vec<i64> = pushes.iter().map(|p| p.guest_id).collect();
        let subs = match state.db(move |c| data::push_subscriptions(c, &ids)).await {
            Ok(s) => s,
            Err(e) => return tracing::error!("couldn't look up browsers to notify: {e:#}"),
        };
        for p in pushes {
            for (_, sub) in subs.iter().filter(|(g, _)| *g == p.guest_id) {
                let (vapid, sub, msg) = (vapid.clone(), sub.clone(), p.msg.clone());
                let endpoint = sub.endpoint.clone();
                match tokio::task::spawn_blocking(move || push::send(&vapid, &sub, &msg)).await {
                    Ok(Ok(push::Sent::Delivered)) => {}
                    Ok(Ok(push::Sent::Gone)) => {
                        if let Err(e) = state
                            .db(move |c| data::delete_push_subscription(c, &endpoint, None))
                            .await
                        {
                            tracing::error!("couldn't forget a browser's subscription: {e:#}");
                        }
                    }
                    Ok(Err(e)) => {
                        tracing::warn!("couldn't notify a browser of \"{}\": {e:#}", p.msg.title)
                    }
                    Err(e) => tracing::error!("notifying a browser: {e}"),
                }
            }
        }
    });
}

/// The block under every notification: why they got it and how to stop.
fn footer(state: &AppState) -> String {
    format!(
        "\n--\nYou get these because you're invited to parties on {site}. Choose which emails you get, \
         or stop them, at {url}/me#notifications\n",
        site = state.site_name(),
        url = state.public_url,
    )
}

/// When, where and how many each guest can bring.
fn details(event: &data::Event) -> String {
    let mut s = format!(
        "When:  {}\n",
        web::describe_when(event.starts_at, event.ends_at)
    );
    if !event.location.is_empty() {
        s += &format!("Where: {}\n", event.location);
    }
    match event.plus_one_limit {
        0 => {}
        1 => s += "You can bring one person.\n",
        n => s += &format!("You can bring up to {n} people.\n"),
    }
    if let Some(by) = event.rsvp_by {
        s += &format!("Please answer by {}.\n", web::describe_when(by, None));
    }
    s
}

/// Where to go from the email. A guest a host just added hasn't opened their
/// first link yet, so they get that (it works once, then they're signed in);
/// everyone else gets the event's page.
fn link(state: &AppState, guest: &data::Guest, event_id: i64) -> String {
    if guest.needs_claim() {
        format!(
            "Open your invitation (this link signs you in, so keep it to yourself):\n{}",
            state.invite_link(&guest.token)
        )
    } else {
        format!("RSVP and details: {}/events/{event_id}", state.public_url)
    }
}

/// Emails the guests just invited to an event. `by` is the host who did it,
/// or None for the admin (then the event's hosts are named); `note` is the
/// host's optional message, quoted whole.
pub fn invited(
    state: &AppState,
    event_id: i64,
    guest_ids: Vec<i64>,
    by: Option<String>,
    note: Option<String>,
) {
    invitation(state, event_id, guest_ids, by, note, false);
}

/// The invitation again, for guests a host invited again who hadn't
/// answered (`data::RESEND_AFTER`): the first may never have reached them.
pub fn invited_again(
    state: &AppState,
    event_id: i64,
    guest_ids: Vec<i64>,
    by: Option<String>,
    note: Option<String>,
) {
    invitation(state, event_id, guest_ids, by, note, true);
}

fn invitation(
    state: &AppState,
    event_id: i64,
    guest_ids: Vec<i64>,
    by: Option<String>,
    note: Option<String>,
    again: bool,
) {
    if !state.notifies() || guest_ids.is_empty() {
        return;
    }
    let state = state.clone();
    tokio::spawn(async move {
        let found = state
            .db(move |c| {
                Ok((
                    data::get_event(c, event_id)?,
                    data::recipients(c, event_id, Some(&guest_ids), data::EmailKind::Invites)?,
                ))
            })
            .await;
        let (Some(event), recipients) = (match found {
            Ok(f) => f,
            Err(e) => {
                return tracing::error!(
                    "couldn't look up invitation emails for event {event_id}: {e:#}"
                );
            }
        }) else {
            return;
        };
        let who = by.unwrap_or_else(|| web::describe_hosts(&event.hosts, "", false));
        let note = note
            .map(|n| format!("A note from {who}:\n\n{n}\n\n"))
            .unwrap_or_default();
        let recipients: Vec<_> = recipients.into_iter().filter(|r| !r.is_host).collect();
        let pushes = recipients
            .iter()
            .filter(|r| r.by_push)
            .map(|r| Push {
                guest_id: r.guest.id,
                msg: Message::new(
                    if again {
                        format!("Still invited: {}", event.title)
                    } else {
                        format!("You're invited: {}", event.title)
                    },
                    &format!(
                        "{who} invited you. {}",
                        web::describe_when(event.starts_at, event.ends_at)
                    ),
                    format!("/events/{}", event.id),
                    format!("event-{}", event.id),
                ),
            })
            .collect();
        push_later(&state, pushes);
        let mails = recipients
            .into_iter()
            .filter(|r| r.by_email)
            .map(|r| Mail {
                to: r.guest.email.clone().unwrap_or_default(),
                subject: if again {
                    format!("Still invited: {}", event.title)
                } else {
                    format!("You're invited: {}", event.title)
                },
                body: format!(
                    "Hi {name},\n\n{who} invited you to {title}{again}.\n\n{note}{details}\n{link}\n{footer}",
                    name = r.guest.name,
                    again = if again {
                        ", and is sending the invitation again in case the first one didn't reach you"
                    } else {
                        ""
                    },
                    title = event.title,
                    details = details(&event),
                    link = link(&state, &r.guest, event.id),
                    footer = footer(&state),
                ),
            })
            .collect();
        send_later(&state, mails);
    });
}

/// Tells the party's guests who want announcements about a host's
/// announcement, except the host who posted it.
pub fn announced(state: &AppState, event_id: i64, author_id: i64, author: String, text: String) {
    if !state.notifies() {
        return;
    }
    let state = state.clone();
    tokio::spawn(async move {
        let found = state
            .db(move |c| {
                Ok((
                    data::get_event(c, event_id)?,
                    data::recipients(c, event_id, None, data::EmailKind::Announcements)?,
                ))
            })
            .await;
        let (Some(event), recipients) = (match found {
            Ok(f) => f,
            Err(e) => {
                return tracing::error!(
                    "couldn't look up announcement emails for event {event_id}: {e:#}"
                );
            }
        }) else {
            return;
        };
        if event.cancelled {
            return;
        }
        let recipients: Vec<_> = recipients
            .into_iter()
            .filter(|r| r.guest.id != author_id)
            .collect();
        let pushes = recipients
            .iter()
            .filter(|r| r.by_push)
            .map(|r| Push {
                guest_id: r.guest.id,
                msg: Message::new(
                    format!("{}: news from {author}", event.title),
                    &text,
                    format!("/events/{}", event.id),
                    format!("event-{}", event.id),
                ),
            })
            .collect();
        push_later(&state, pushes);
        let mails = recipients
            .into_iter()
            .filter(|r| r.by_email)
            .map(|r| Mail {
                to: r.guest.email.clone().unwrap_or_default(),
                subject: format!("{}: news from {author}", event.title),
                body: format!(
                    "Hi {name},\n\n{author} posted this about {title}:\n\n{text}\n\n{details}\n{link}\n{footer}",
                    name = r.guest.name,
                    title = event.title,
                    details = details(&event),
                    link = link(&state, &r.guest, event.id),
                    footer = footer(&state),
                ),
            })
            .collect();
        send_later(&state, mails);
    });
}

/// Tells everyone else in a comment thread about a new reply (see
/// `data::reply_recipients`): by email, the whole reply, never cut.
pub fn replied(state: &AppState, reply_id: i64, author: String, text: String) {
    if !state.notifies() {
        return;
    }
    let state = state.clone();
    tokio::spawn(async move {
        let found = state
            .db(move |c| {
                let Some((root, to)) = data::reply_recipients(c, reply_id)? else {
                    return Ok(None);
                };
                let ids: Vec<i64> = to.iter().map(|r| r.guest.id).collect();
                data::note_reply_mails(c, root.id, &ids, crate::clock::now())?;
                Ok(data::get_event(c, root.event_id)?.map(|e| (root, to, e)))
            })
            .await;
        let (root, recipients, event) = match found {
            Ok(Some(f)) => f,
            Ok(None) => return,
            Err(e) => {
                return tracing::error!(
                    "couldn't look up reply emails for comment {reply_id}: {e:#}"
                );
            }
        };
        let private = if root.private {
            "\n(Private: only you and the hosts see this thread.)\n"
        } else {
            ""
        };
        let pushes = recipients
            .iter()
            .filter(|r| r.by_push)
            .map(|r| Push {
                guest_id: r.guest.id,
                msg: Message::new(
                    format!("{}: {author} replied", event.title),
                    &text,
                    format!("/events/{}#comment-{reply_id}", event.id),
                    format!("thread-{}", root.id),
                ),
            })
            .collect();
        push_later(&state, pushes);
        let mails = recipients
            .into_iter()
            .filter(|r| r.by_email)
            .map(|r| r.guest)
            .map(|g| {
                let theirs = if g.id == root.guest_id { "your comment".to_string() } else { format!("{}'s comment", root.author) };
                Mail {
                    to: g.email.clone().unwrap_or_default(),
                    subject: format!("{}: {author} replied", event.title),
                    body: format!(
                        "Hi {name},\n\n{author} replied to {theirs} on {title}:\n\n{text}\n{private}\n\
                         The thread started with:\n{root_text}\n\n{url}/events/{id}#comment-{reply_id}\n\n\
                         Until you look at the party again, this is the only email about more replies in this thread.\n{footer}",
                        name = g.name,
                        title = event.title,
                        root_text = root.content,
                        url = state.public_url,
                        id = event.id,
                        footer = footer(&state),
                    ),
                }
            })
            .collect();
        send_later(&state, mails);
    });
}

/// Emails the people a change affects: a new time or place, a cancellation
/// or a restore. Not plain edits (a new description or title), and not
/// `actor`, who made the change (None: the admin, who is the default host).
/// A new time or place waits `data::CHANGE_MAIL_WAIT` for further edits and
/// goes out as one email (see `send_due_changes`); a cancellation or
/// restore goes now.
pub fn changed(
    state: &AppState,
    event: data::Event,
    change: data::EventChange,
    actor: Option<i64>,
) {
    if !state.notifies() {
        return;
    }
    if change.kind == data::ChangeKind::Edited && !change.before.moved() {
        return;
    }
    let state = state.clone();
    tokio::spawn(async move {
        let event_id = event.id;
        let queued = match change.kind {
            data::ChangeKind::Edited => state
                .db(move |c| data::queue_change_mail(c, &change, actor))
                .await
                .map(|_| None),
            data::ChangeKind::Cancelled => state
                .db(move |c| data::drop_change_mail(c, event_id))
                .await
                .map(|_| Some(change)),
            data::ChangeKind::Restored => Ok(Some(change)),
        };
        match queued {
            Ok(Some(change)) => send_change(state, event, change, actor).await,
            Ok(None) => {}
            Err(e) => tracing::error!("couldn't queue change emails for event {event_id}: {e:#}"),
        }
    });
}

/// Sends the edit emails whose wait is over.
pub async fn send_due_changes(state: &AppState) -> anyhow::Result<usize> {
    let due = state.db(data::take_due_change_mail).await?;
    let count = due.len();
    for (change, event, actor) in due {
        send_change(state.clone(), event, change, actor).await;
    }
    Ok(count)
}

async fn send_change(
    state: AppState,
    event: data::Event,
    change: data::EventChange,
    actor: Option<i64>,
) {
    {
        let event_id = event.id;
        let found = state
            .db(move |c| {
                let admin = data::default_host(c)?.map(|h| h.id);
                Ok((
                    data::recipients(c, event_id, None, data::EmailKind::Changes)?,
                    admin,
                ))
            })
            .await;
        let (recipients, actor) = match found {
            Ok((r, admin)) => (r, actor.or(admin)),
            Err(e) => {
                return tracing::error!(
                    "couldn't look up change emails for event {event_id}: {e:#}"
                );
            }
        };
        let (headline, summary) = web::describe_change(&change, &event);
        let ask_again = match change.kind {
            data::ChangeKind::Cancelled => "",
            _ => "\nIf that changes your plans, update your RSVP.\n",
        };
        let recipients: Vec<_> = recipients
            .into_iter()
            .filter(|r| Some(r.guest.id) != actor)
            // Someone who said no doesn't need to hear it's off.
            .filter(|r| {
                !(change.kind == data::ChangeKind::Cancelled && r.response.as_deref() == Some("no"))
            })
            .collect();
        let pushes = recipients
            .iter()
            .filter(|r| r.by_push)
            .map(|r| Push {
                guest_id: r.guest.id,
                msg: Message::new(
                    headline.clone(),
                    &summary,
                    format!("/events/{event_id}"),
                    format!("event-{event_id}"),
                ),
            })
            .collect();
        push_later(&state, pushes);
        let mails = recipients
            .into_iter()
            .filter(|r| r.by_email)
            .map(|r| Mail {
                to: r.guest.email.clone().unwrap_or_default(),
                subject: headline.clone(),
                body: format!(
                    "Hi {name},\n\n{summary}\n{ask_again}\n{link}\n{footer}",
                    name = r.guest.name,
                    link = link(&state, &r.guest, event_id),
                    footer = footer(&state),
                ),
            })
            .collect();
        send_later(&state, mails);
    }
}

/// Tells the guest who asked that the host invited the person they asked
/// for. (A "no" isn't emailed; they see it on the party's page.)
pub fn request_invited(state: &AppState, request: data::InviteRequest, host_name: String) {
    if !state.notifies() {
        return;
    }
    let state = state.clone();
    tokio::spawn(async move {
        let (event_id, guest_id) = (request.event_id, request.requested_by);
        let found = state
            .db(move |c| {
                Ok((
                    data::get_event(c, event_id)?,
                    data::recipients(c, event_id, Some(&[guest_id]), data::EmailKind::Requests)?,
                ))
            })
            .await;
        let Ok((Some(event), recipients)) = found else {
            return;
        };
        let pushes = recipients
            .iter()
            .filter(|r| r.by_push)
            .map(|r| Push {
                guest_id: r.guest.id,
                msg: Message::new(
                    format!("{host_name} invited {}", request.name),
                    &format!("You asked them to, for {}.", event.title),
                    format!("/events/{event_id}"),
                    format!("event-{event_id}"),
                ),
            })
            .collect();
        push_later(&state, pushes);
        let mails = recipients
            .into_iter()
            .filter(|r| r.by_email)
            .map(|r| Mail {
                to: r.guest.email.clone().unwrap_or_default(),
                subject: format!("{host_name} invited {} to {}", request.name, event.title),
                body: format!(
                    "Hi {name},\n\nYou asked {host_name} to invite {who} to {title}, and they did.\n\n{url}/events/{event_id}\n{footer}",
                    name = r.guest.name,
                    who = request.name,
                    title = event.title,
                    url = state.public_url,
                    footer = footer(&state),
                ),
            })
            .collect();
        send_later(&state, mails);
    });
}

/// Sends day-before reminders forever, checking every `REMINDER_CHECK`.
/// Does nothing with email and browser notifications both off.
pub fn spawn_reminders(state: AppState) {
    if !state.notifies() {
        return;
    }
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(REMINDER_CHECK);
        loop {
            tick.tick().await;
            if let Err(e) = send_reminders(&state).await {
                tracing::error!("reminders: {e:#}");
            }
        }
    });
}

/// One pass of the reminder loop.
pub async fn send_reminders(state: &AppState) -> anyhow::Result<usize> {
    // Edit emails ride the same loop: both run on the (simulated) clock.
    if let Err(e) = send_due_changes(state).await {
        tracing::error!("change emails: {e:#}");
    }
    // Digests are email only: without email, leave them due.
    if state.mailer.is_some()
        && let Err(e) = send_digests(state).await
    {
        tracing::error!("comment digests: {e:#}");
    }
    let now = state.now().datetime();
    let now_utc = crate::clock::now();
    let due = state
        .db(move |c| data::take_due_reminders(c, now, now_utc))
        .await?;
    let count = due.len();
    let when = |event: &data::Event| {
        if event.starts_at.date() == now.date() {
            "Today"
        } else {
            "Tomorrow"
        }
    };
    let pushes = due
        .iter()
        .filter(|(r, _)| r.by_push)
        .map(|(r, event)| Push {
            guest_id: r.guest.id,
            msg: Message::new(
                format!("{}: {}", when(event), event.title),
                &match event.location.as_str() {
                    "" => web::describe_when(event.starts_at, event.ends_at),
                    at => format!(
                        "{}, {at}",
                        web::describe_when(event.starts_at, event.ends_at)
                    ),
                },
                format!("/events/{}", event.id),
                format!("event-{}", event.id),
            ),
        })
        .collect();
    push_later(state, pushes);
    let mails = due
        .into_iter()
        .filter(|(r, _)| r.by_email)
        .map(|(r, event)| {
            let answer = if r.is_host {
                "You're hosting."
            } else if r.response.as_deref() == Some("maybe") {
                "You said maybe. If you know now, let the host know."
            } else {
                "You said you're going."
            };
            Mail {
                to: r.guest.email.clone().unwrap_or_default(),
                subject: format!("{}: {}", when(&event), event.title),
                body: format!(
                    "Hi {name},\n\nA reminder: {title} is coming up.\n\n{details}\n{answer}\n\n{link}\n{footer}",
                    name = r.guest.name,
                    title = event.title,
                    details = details(&event),
                    link = link(state, &r.guest, event.id),
                    footer = footer(state),
                ),
            }
        })
        .collect();
    if count > 0 {
        tracing::info!("sending {count} reminders");
    }
    send_later(state, mails);
    Ok(count)
}

/// Sends the daily and weekly comment digests that are due: one email per
/// guest with the new comments on their parties, grouped by party.
pub async fn send_digests(state: &AppState) -> anyhow::Result<usize> {
    let (now_utc, tz) = (crate::clock::now(), state.tz.clone());
    let due = state
        .db(move |c| data::take_due_digests(c, now_utc, &tz))
        .await?;
    let count = due.len();
    let mails = due
        .into_iter()
        .map(|(guest, period, comments)| {
            let mut body = format!(
                "Hi {},\n\n{} on your parties {}:\n",
                guest.name,
                if comments.len() == 1 {
                    "One new comment".to_string()
                } else {
                    format!("{} new comments", comments.len())
                },
                if period == "daily" {
                    "since yesterday"
                } else {
                    "this week"
                },
            );
            let mut parties = 0;
            let mut last = None;
            for c in &comments {
                if last != Some(c.event_id) {
                    parties += 1;
                    last = Some(c.event_id);
                    body += &format!(
                        "\n{}\n{}/events/{}\n",
                        c.event_title, state.public_url, c.event_id
                    );
                }
                // The whole comment, however long: never cut (the footer's
                // opt-out comes after it).
                let private = if c.private {
                    " (to the hosts only)"
                } else {
                    ""
                };
                body += &format!(
                    "  {}{private}: {}\n",
                    c.author,
                    c.content.replace('\n', "\n    ")
                );
            }
            body += &footer(state);
            Mail {
                to: guest.email.clone().unwrap_or_default(),
                subject: if parties == 1 {
                    format!("New comments: {}", comments[0].event_title)
                } else {
                    format!("New comments on {parties} parties")
                },
                body,
            }
        })
        .collect();
    if count > 0 {
        tracing::info!("sending {count} comment digests");
    }
    send_later(state, mails);
    Ok(count)
}
