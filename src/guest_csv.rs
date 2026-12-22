//! Guest lists as CSV: the export behind `party-time guest export` and the
//! hosts' "Download guest list" button, and the parser behind
//! `party-time guest import`.
//!
//! Admin exports carry each guest's `email` and invite `link`, ready for a
//! mail merge ("Hi {{name}}, you're invited: {{link}}").
//!
//! Exports are re-importable: the importer reads `guest_id`, `name`,
//! `email` and `host` by header name and ignores every other column, so a
//! downloaded list can be fed straight back in to invite the same people to
//! another event.

use anyhow::{Context, bail};
use jiff::tz::TimeZone;

use crate::data::{Guest, ImportRow, Rsvp};

/// Who the export is for.
#[derive(Clone, Copy)]
pub enum Audience<'a> {
    /// Everything, for mail merges: emails and each guest's invite link,
    /// built by `link`.
    Admin { link: &'a dyn Fn(&Guest) -> String },
    /// No emails (only the admin manages those) and no links: a link is
    /// the guest's whole login, to every party they're invited to.
    Host,
}

/// An event's guest list: everyone invited, hosts first, with their answers.
pub fn event_guest_list(rows: &[Rsvp], tz: &TimeZone, audience: Audience<'_>) -> String {
    let mut header = vec!["guest_id", "name"];
    if let Audience::Admin { .. } = audience {
        header.extend(["email", "link"]);
    }
    header.extend([
        "response",
        "plus_ones",
        "plus_one_names",
        "host",
        "responded_at",
        "note",
    ]);
    let mut w = writer();
    w.write_record(&header).expect("writing to memory");
    for r in rows {
        let mut record = vec![r.guest.id.to_string(), cell(&r.guest.name)];
        if let Audience::Admin { link } = audience {
            record.push(cell(r.guest.email.as_deref().unwrap_or("")));
            record.push(link(&r.guest));
        }
        record.push(r.response.clone().unwrap_or_default());
        record.push(r.plus_ones.to_string());
        record.push(cell(&r.plus_one_names));
        record.push(if r.is_host { "yes" } else { "" }.to_string());
        record.push(
            r.responded_at
                .map(|t| {
                    t.to_zoned_datetime(tz.clone())
                        .strftime("%Y-%m-%d %H:%M")
                        .to_string()
                })
                .unwrap_or_default(),
        );
        record.push(cell(&r.host_note));
        w.write_record(&record).expect("writing to memory");
    }
    finish(w)
}

/// A download name like `friendsgiving-guests.csv`.
pub fn file_name(event: &crate::data::Event) -> String {
    let mut slug = String::new();
    for ch in event.title.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
        } else if !slug.ends_with('-') && !slug.is_empty() {
            slug.push('-');
        }
    }
    let slug = slug.trim_end_matches('-');
    if slug.is_empty() {
        format!("event-{}-guests.csv", event.id)
    } else {
        format!("{slug}-guests.csv")
    }
}

/// Every guest (admin only), with email and invite link for mail merges.
pub fn all_guests(rows: &[(Guest, i64)], link: &dyn Fn(&Guest) -> String) -> String {
    let mut w = writer();
    w.write_record(["guest_id", "name", "email", "link", "invitations"])
        .expect("writing to memory");
    for (g, invitations) in rows {
        w.write_record([
            g.id.to_string(),
            cell(&g.name),
            cell(g.email.as_deref().unwrap_or("")),
            link(g),
            invitations.to_string(),
        ])
        .expect("writing to memory");
    }
    finish(w)
}

/// Parses an import file. It needs a header row with a `name` or
/// `guest_id` column; `email` and `host` are optional and anything else is
/// ignored. Header names are matched case-insensitively, so "Name" and
/// "Email" from a spreadsheet work too.
pub fn parse_import(text: &str) -> anyhow::Result<Vec<ImportRow>> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut r = csv::ReaderBuilder::new()
        .flexible(true)
        .trim(csv::Trim::All)
        .from_reader(text.as_bytes());
    let headers: Vec<String> = r
        .headers()
        .context("reading the header row")?
        .iter()
        .map(normalize)
        .collect();
    let col = |names: &[&str]| headers.iter().position(|h| names.contains(&h.as_str()));
    let id_col = col(&["guest_id", "id"]);
    let name_col = col(&["name", "guest"]);
    let email_col = col(&["email", "e-mail", "email_address"]);
    let host_col = col(&["host"]);
    if id_col.is_none() && name_col.is_none() {
        bail!(
            "the first row must be a header with a `name` (or `guest_id`) column; found {headers:?}"
        );
    }
    let mut rows = Vec::new();
    for record in r.records() {
        let record = record.context("reading CSV")?;
        // The reader's own line count skips blank lines; count from the byte offset.
        let line = record.position().map_or(0, |p| {
            // The record's position can include blank lines skipped before it.
            let bytes = text.as_bytes();
            let mut start = (p.byte() as usize).min(bytes.len());
            while matches!(bytes.get(start), Some(b'\n' | b'\r')) {
                start += 1;
            }
            bytes[..start].iter().filter(|&&b| b == b'\n').count() as u64 + 1
        });
        let get = |i: Option<usize>| {
            i.and_then(|i| record.get(i))
                .map(uncell)
                .filter(|v| !v.is_empty())
        };
        if record.iter().all(|v| v.is_empty()) {
            continue;
        }
        let guest_id = match get(id_col) {
            Some(v) => Some(
                v.parse::<i64>()
                    .with_context(|| format!("line {line}: guest_id {v:?} isn't a number"))?,
            ),
            None => None,
        };
        let name = get(name_col).unwrap_or_default();
        if guest_id.is_none() && name.is_empty() {
            bail!("line {line}: needs a name or a guest_id");
        }
        let email = get(email_col);
        if let Some(e) = &email
            && !e.contains('@')
        {
            bail!("line {line}: {e:?} doesn't look like an email address");
        }
        let host = match get(host_col).map(|v| v.to_ascii_lowercase()) {
            None => false,
            Some(v) if ["yes", "y", "true", "1", "x", "host"].contains(&v.as_str()) => true,
            Some(v) if ["no", "n", "false", "0"].contains(&v.as_str()) => false,
            Some(v) => bail!("line {line}: host should be yes or no, not {v:?}"),
        };
        rows.push(ImportRow {
            line,
            guest_id,
            name,
            email,
            host,
        });
    }
    if rows.is_empty() {
        bail!("no guests found below the header row");
    }
    Ok(rows)
}

fn normalize(h: &str) -> String {
    h.trim()
        .to_ascii_lowercase()
        .replace([' ', '-'], "_")
        .replace("e_mail", "email")
}

fn writer() -> csv::Writer<Vec<u8>> {
    csv::WriterBuilder::new()
        .terminator(csv::Terminator::CRLF)
        .from_writer(Vec::new())
}

fn finish(w: csv::Writer<Vec<u8>>) -> String {
    String::from_utf8(w.into_inner().expect("writing to memory")).expect("CSV of UTF-8 strings")
}

/// Spreadsheets run cells that start with these as formulas. Names and
/// emails are free text, so quote them with a leading apostrophe on the way
/// out (and drop it again on the way in).
const FORMULA_START: [char; 6] = ['=', '+', '-', '@', '\t', '\r'];

fn cell(v: &str) -> String {
    if v.starts_with(FORMULA_START) {
        format!("'{v}")
    } else {
        v.to_string()
    }
}

fn uncell(v: &str) -> String {
    match v.strip_prefix('\'') {
        Some(rest) if rest.starts_with(FORMULA_START) => rest.to_string(),
        _ => v.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn guest(id: i64, name: &str, email: Option<&str>) -> Guest {
        Guest {
            id,
            name: name.into(),
            email: email.map(Into::into),
            token: "t".into(),
            feed_token: "f".into(),
            calendar_token: "c".into(),
            can_create_events: false,
            added_by: None,
            claimed: false,
        }
    }

    #[test]
    fn host_export_omits_emails_and_round_trips() {
        let rows = vec![
            Rsvp {
                guest: guest(1, "Maya", Some("maya@example.test")),
                response: Some("yes".into()),
                is_host: true,
                responded_at: None,
                plus_ones: 2,
                plus_one_names: "Ana, Luis".into(),
                host_note: String::new(),
                private: false,
            },
            Rsvp {
                guest: guest(7, "=HYPERLINK(\"x\")", None),
                response: None,
                is_host: false,
                responded_at: None,
                plus_ones: 0,
                plus_one_names: String::new(),
                host_note: String::new(),
                private: false,
            },
            Rsvp {
                guest: guest(9, "O'Brien, Pat", Some("pat@example.test")),
                response: Some("maybe".into()),
                is_host: false,
                responded_at: None,
                plus_ones: 0,
                plus_one_names: String::new(),
                host_note: String::new(),
                private: false,
            },
        ];
        let csv = event_guest_list(&rows, &TimeZone::UTC, Audience::Host);
        assert!(!csv.contains("maya@example.test"));
        assert!(!csv.contains("/i/"), "hosts never get other guests' links");
        assert!(csv.starts_with(
            "guest_id,name,response,plus_ones,plus_one_names,host,responded_at,note\r\n"
        ));
        assert!(csv.contains("1,Maya,yes,2,\"Ana, Luis\",yes,"), "{csv}");
        assert!(
            csv.contains("'=HYPERLINK"),
            "formula cells are defused: {csv}"
        );
        let back = parse_import(&csv).unwrap();
        assert_eq!(back.len(), 3);
        assert_eq!(back[0].guest_id, Some(1));
        assert!(back[0].host);
        assert_eq!(back[1].name, "=HYPERLINK(\"x\")");
        assert_eq!(back[2].name, "O'Brien, Pat");
        assert!(!back[2].host);
    }

    #[test]
    fn admin_export_has_mail_merge_columns_and_round_trips() {
        let link = |g: &Guest| format!("https://party.example/i/{}", g.token);
        let rows = vec![Rsvp {
            guest: guest(3, "Theo", Some("theo@example.test")),
            response: None,
            is_host: false,
            responded_at: None,
            plus_ones: 0,
            plus_one_names: String::new(),
            host_note: String::new(),
            private: false,
        }];
        let csv = event_guest_list(&rows, &TimeZone::UTC, Audience::Admin { link: &link });
        assert!(csv.starts_with("guest_id,name,email,link,response,plus_ones,plus_one_names,host,responded_at,note\r\n"), "{csv}");
        assert!(
            csv.contains("theo@example.test,https://party.example/i/t,"),
            "{csv}"
        );
        let back = parse_import(&csv).unwrap();
        assert_eq!(back[0].email.as_deref(), Some("theo@example.test"));

        let all = all_guests(&[(guest(3, "Theo", Some("theo@example.test")), 2)], &link);
        assert_eq!(
            all,
            "guest_id,name,email,link,invitations\r\n3,Theo,theo@example.test,https://party.example/i/t,2\r\n"
        );
    }

    #[test]
    fn spreadsheet_headers_and_blank_lines() {
        let rows = parse_import(
            "\u{feff}Name,E-mail,Phone\nRosa Delgado,,555\n\n Ben Okoro , ben@example.test ,\n",
        )
        .unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].email, None);
        assert_eq!(rows[1].name, "Ben Okoro");
        assert_eq!(rows[1].email.as_deref(), Some("ben@example.test"));
        assert_eq!(rows[1].line, 4);
    }

    #[test]
    fn rejects_bad_input() {
        assert!(parse_import("phone\n555\n").is_err());
        assert!(parse_import("name\n").is_err());
        assert!(parse_import("name,email\nRosa,not-an-email\n").is_err());
        assert!(parse_import("guest_id\nabc\n").is_err());
        assert!(parse_import("name,host\nRosa,maybe\n").is_err());
    }
}
