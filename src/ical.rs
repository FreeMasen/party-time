//! A guest's calendar subscription (iCalendar, RFC 5545): one VEVENT per
//! party they're invited to or hosting. Comments are left out on purpose.
//! Calendar apps poll the URL, so edits, cancellations and new invitations
//! show up on their own.

use jiff::{Timestamp, civil::DateTime, tz::TimeZone};

use crate::data::Event;

/// One VEVENT's worth of data.
pub struct CalendarEntry<'a> {
    pub event: &'a Event,
    /// The guest's answer: "yes", "no", "maybe" or none yet.
    pub response: Option<&'a str>,
    pub is_host: bool,
    /// "Alice and Bob", as the site words it.
    pub hosts: String,
    /// How many times the event was edited, cancelled or restored. Calendar
    /// apps use it to tell a newer copy from an older one.
    pub sequence: i64,
    /// When it last changed (or the invitation, if it never has).
    pub last_modified: Timestamp,
    /// The event's page, without any token.
    pub url: String,
    /// Who the guest said they're bringing.
    pub plus_ones: i64,
    pub plus_one_names: &'a str,
    /// The hosts' announcements, oldest first: "Ines, Mar 3: Bring a coat".
    pub announcements: Vec<String>,
}

pub struct Calendar<'a> {
    /// Shown as the calendar's name in apps that support it.
    pub name: &'a str,
    /// The site's host name, for globally unique UIDs.
    pub uid_domain: &'a str,
    /// The zone the events' wall-clock times are in.
    pub tz: &'a TimeZone,
    pub now: Timestamp,
    pub entries: Vec<CalendarEntry<'a>>,
}

impl Calendar<'_> {
    pub fn render(&self) -> String {
        let mut out = Ical::default();
        out.line("BEGIN:VCALENDAR");
        out.line("VERSION:2.0");
        out.line("PRODID:-//party-time//Party Party Party//EN");
        out.line("CALSCALE:GREGORIAN");
        out.line("METHOD:PUBLISH");
        out.prop("X-WR-CALNAME", self.name);
        // Hints for how often to re-fetch (Apple and Outlook honor these).
        out.line("REFRESH-INTERVAL;VALUE=DURATION:PT1H");
        out.line("X-PUBLISHED-TTL:PT1H");
        for e in &self.entries {
            self.event(&mut out, e);
        }
        out.line("END:VCALENDAR");
        out.0
    }

    fn event(&self, out: &mut Ical, e: &CalendarEntry<'_>) {
        let ev = e.event;
        out.line("BEGIN:VEVENT");
        out.line(&format!("UID:party-{}@{}", ev.id, self.uid_domain));
        out.line(&format!("DTSTAMP:{}", utc(self.now)));
        out.line(&format!("LAST-MODIFIED:{}", utc(e.last_modified)));
        out.line(&format!("SEQUENCE:{}", e.sequence));
        // UTC instants need no VTIMEZONE and every client reads them the same.
        out.line(&format!("DTSTART:{}", self.civil_utc(ev.starts_at)));
        if let Some(end) = ev.ends_at {
            out.line(&format!("DTEND:{}", self.civil_utc(end)));
        }
        let summary = if ev.cancelled {
            format!("Cancelled: {}", ev.title)
        } else {
            ev.title.clone()
        };
        out.prop("SUMMARY", &summary);
        if !ev.location.is_empty() {
            out.prop("LOCATION", &ev.location);
        }
        out.prop("DESCRIPTION", &self.description(e));
        out.prop("URL", &e.url);
        out.line(if ev.cancelled {
            "STATUS:CANCELLED"
        } else {
            "STATUS:CONFIRMED"
        });
        // A party you said no to (or that's off) shouldn't block your day.
        let free = ev.cancelled || e.response == Some("no");
        out.line(if free {
            "TRANSP:TRANSPARENT"
        } else {
            "TRANSP:OPAQUE"
        });
        out.line("END:VEVENT");
    }

    fn description(&self, e: &CalendarEntry<'_>) -> String {
        let mut lines = Vec::new();
        if e.event.cancelled {
            lines.push("This party was cancelled.".to_string());
        }
        lines.push(format!("Hosted by {}.", e.hosts));
        lines.push(
            match (e.is_host, e.response) {
                (true, _) => "You're hosting.",
                (_, Some("yes")) => "You said you're going.",
                (_, Some("maybe")) => "You said maybe.",
                (_, Some("no")) => "You said you can't make it.",
                _ => "You haven't RSVPed yet.",
            }
            .to_string(),
        );
        if e.plus_ones > 0 && e.response == Some("yes") {
            let who = if e.plus_one_names.trim().is_empty() {
                String::new()
            } else {
                format!(": {}", e.plus_one_names.trim())
            };
            lines.push(format!(
                "You're bringing {}{who}.",
                crate::data::people(e.plus_ones)
            ));
        }
        if !e.event.description.trim().is_empty() {
            lines.push(String::new());
            lines.push(e.event.description.trim().to_string());
        }
        if !e.announcements.is_empty() {
            lines.push(String::new());
            lines.push("From the hosts:".to_string());
            lines.extend(e.announcements.iter().map(|a| format!("- {a}")));
        }
        lines.push(String::new());
        lines.push(format!("RSVP and comments: {}", e.url));
        lines.join("\n")
    }

    fn civil_utc(&self, dt: DateTime) -> String {
        match dt.to_zoned_datetime(self.tz.clone()) {
            Ok(z) => utc(z.timestamp()),
            // Can't happen for a real zone; fall back to "floating" local time.
            Err(_) => dt.strftime("%Y%m%dT%H%M%S").to_string(),
        }
    }
}

fn utc(ts: Timestamp) -> String {
    ts.strftime("%Y%m%dT%H%M%SZ").to_string()
}

/// Content lines: CRLF endings, folded at 75 octets.
#[derive(Default)]
struct Ical(String);

impl Ical {
    /// A property with a text value, escaped.
    fn prop(&mut self, name: &str, value: &str) {
        self.line(&format!("{name}:{}", escape(value)));
    }

    fn line(&mut self, line: &str) {
        // RFC 5545 §3.1: lines longer than 75 octets continue on the next
        // line after CRLF + a space, never splitting a UTF-8 character.
        let mut width = 0;
        for ch in line.chars() {
            let len = ch.len_utf8();
            if width + len > 75 {
                self.0.push_str("\r\n ");
                width = 1;
            }
            self.0.push(ch);
            width += len;
        }
        self.0.push_str("\r\n");
    }
}

/// TEXT escaping (RFC 5545 §3.3.11).
fn escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            ';' => out.push_str("\\;"),
            ',' => out.push_str("\\,"),
            '\n' => out.push_str("\\n"),
            '\r' => {}
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(cancelled: bool, ends: bool) -> Event {
        Event {
            id: 7,
            title: "Fourth of July BBQ; bring chairs, please".into(),
            starts_at: "2027-07-03T18:00".parse().unwrap(),
            ends_at: ends.then(|| "2027-07-03T23:00".parse().unwrap()),
            location: "Ines's backyard".into(),
            description: "Burgers, veggie dogs.\nRain plan: TBD \\ maybe".into(),
            hosts: vec!["Ines".into()],
            cancelled,
            plus_one_limit: 1,
            rsvp_by: None,
        }
    }

    fn render(ev: &Event, response: Option<&str>) -> String {
        let tz = TimeZone::get("America/Chicago").unwrap();
        Calendar {
            name: "Party Party Party",
            uid_domain: "party.example.com",
            tz: &tz,
            now: "2027-06-01T12:00:00Z".parse().unwrap(),
            entries: vec![CalendarEntry {
                announcements: Vec::new(),
                event: ev,
                response,
                is_host: false,
                hosts: "Ines".into(),
                sequence: 2,
                last_modified: "2027-05-30T09:00:00Z".parse().unwrap(),
                url: "https://party.example.com/events/7".into(),
                plus_ones: 0,
                plus_one_names: "",
            }],
        }
        .render()
    }

    /// Undoes folding, for assertions.
    fn unfold(s: &str) -> String {
        s.replace("\r\n ", "")
    }

    #[test]
    fn event_fields() {
        let ics = render(&event(false, true), Some("yes"));
        assert!(ics.starts_with("BEGIN:VCALENDAR\r\nVERSION:2.0\r\n"));
        assert!(ics.ends_with("END:VCALENDAR\r\n"));
        let ics = unfold(&ics);
        // 6pm Chicago (CDT, UTC-5) is 23:00 UTC.
        assert!(ics.contains("\r\nDTSTART:20270703T230000Z\r\n"));
        assert!(ics.contains("\r\nDTEND:20270704T040000Z\r\n"));
        assert!(ics.contains("\r\nUID:party-7@party.example.com\r\n"));
        assert!(ics.contains("\r\nSEQUENCE:2\r\n"));
        assert!(ics.contains("\r\nSUMMARY:Fourth of July BBQ\\; bring chairs\\, please\r\n"));
        assert!(ics.contains("\r\nSTATUS:CONFIRMED\r\nTRANSP:OPAQUE\r\n"));
        assert!(ics.contains(
            "You said you're going.\\n\\nBurgers\\, veggie dogs.\\nRain plan: TBD \\\\ maybe"
        ));
        assert!(!ics.contains("\r\nCOMMENT"), "no comments in calendars");
    }

    #[test]
    fn cancelled_and_declined_are_free_time() {
        let ics = unfold(&render(&event(true, false), Some("yes")));
        assert!(ics.contains("SUMMARY:Cancelled: Fourth"));
        assert!(ics.contains("STATUS:CANCELLED\r\nTRANSP:TRANSPARENT"));
        assert!(!ics.contains("DTEND"));
        let ics = unfold(&render(&event(false, true), Some("no")));
        assert!(ics.contains("STATUS:CONFIRMED\r\nTRANSP:TRANSPARENT"));
    }

    #[test]
    fn long_lines_fold_without_splitting_characters() {
        let mut out = Ical::default();
        let long = "DESCRIPTION:".to_string() + &"🎉".repeat(40);
        out.line(&long);
        for line in out.0.split("\r\n").filter(|l| !l.is_empty()) {
            assert!(line.len() <= 75, "{} octets: {line}", line.len());
        }
        assert_eq!(unfold(&out.0), long + "\r\n");
    }
}
