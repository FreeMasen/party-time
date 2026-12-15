# Usability study: a simulated year

`simulate_year.py` replays 2027 for a friend group against a real
party-time server, then has each participant answer a survey based on what
happened to them.

```sh
python3 study/simulate_year.py             # builds target/sim, writes study/out/
python3 study/simulate_year.py --seed 7    # a different year
```

It needs only Python 3.11+ and cargo. The first run compiles DuckDB (several
minutes); after that a run takes a few minutes.

## How it works

- **A real server.** The script builds party-time with the `sim-clock`
  feature, in `target/sim` so your normal build is untouched. That feature
  adds `POST /clock` to the admin API. Before each action the script moves
  the server's clock to the simulated moment. RSVP deadlines, past events,
  feed timestamps and comment times all follow the simulated date. Never
  build production with this feature.
- **Real actions.** Maya, the admin, uses the CLI. She adds the group
  and each party's guest list with `guest import`, creates parties with
  `event add` (for friends who can't yet create their own), lets keen
  hosts use the site's "Plan a party" form with `guest allow-events`,
  adds co-hosts with `host add`, fixes a used-up link with `rotate-link`,
  mail-merges invite links and change notices from
  `guest export`, moves and cancels parties with `event edit` and
  `event cancel`, and takes a monthly `snapshot`. Everyone else uses the
  website over HTTP, with one cookie jar per device. Hosts check their
  guest list on the event page, and some download it as CSV. Feed readers
  poll their Atom feed. Calendar subscribers (`CALENDAR_APPS`) subscribe
  from the events page, and their app polls the `.ics` URL every few hours
  (Apple) or once or twice a day (Google). Every fetch is checked for
  correct times, cancellations and the surprise party staying hidden. Blocked RSVPs (409), lost-cookie 404s, banners and
  privacy checks all come from the server's actual responses.
- **Hosts invite their own guests** by email from the party page. Three
  newcomers (`NEWCOMERS`) join that way mid-year and claim their one-time
  link. `LINK_TESTER` is the host who opens a newcomer's link before sending
  it, and `SELF_ROTATOR` is the guest who makes themselves a new link.
- **Simulated people.** `PERSONAS` defines 12 friends and 6 partners or
  plus-ones. Each persona's traits decide behavior:
  - how they hear about invites: feed, a weekly look at the site, or only
    when texted;
  - how fast they RSVP and how flaky they are;
  - whether they get a new phone partway through the year.
- **The calendar.** Every friend gets a birthday party. Theo's is a
  surprise, hosted by others. There's also one seasonal party a month
  (`SEASONAL`). The July BBQ gets rained out and moved a week, and
  Marcus's birthday is cancelled. Guests hear about each change from the
  banner, their feed, the host's texts or Maya's mail merge, or not at all.
- **The survey.** Each participant's System Usability Scale (SUS) score, task
  ratings, Net Promoter Score (NPS) and written comments come from their own
  incidents. Examples: a lost cookie, showing up to a cancelled party, a host
  who can't see names. The written comments name the actual events. The
  answers are **synthetic**. Use them to rank where the friction is, not as a
  stand-in for asking real people.

## Output (`study/out/`)

| File | What |
|---|---|
| `report.md` | summary numbers, the survey table, every response |
| `metrics.json` | invitation funnel, waits, CLI usage, HTTP latency, privacy checks |
| `survey.json` | each response with the incidents behind it |
| `diary.jsonl` | every action in time order |
| `cli_log.json` | every admin command, as typed |
| `study.duckdb` | the year's database; open it with `party-time --db study/out/study.duckdb …` |
