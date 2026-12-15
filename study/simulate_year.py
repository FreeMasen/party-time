#!/usr/bin/env python3
"""Usability study: a simulated year of parties for one friend group.

Drives a real party-time server (built with the `sim-clock` feature) through
2027 the way a group of friends would use it, then has every participant
fill in a survey grounded in what actually happened to them.

* Maya is the group's admin: she runs the CLI. Everyone else hosts too, but
  has to text Maya to create their party, until she lets them use the
  "Plan a party" form (Ines and Theo from the start, anyone else after
  their second request). Either way the host invites their own guests by
  email from the party's page; Maya only imports lists for her own
  parties and adds co-hosts. She mail-merges everyone's link at the start.
* Newcomers (Carmen, Raj, Zoe) join mid-year when a host adds them by
  email. Their link works once: opening it gives them their own and lands
  them on "Your link" (Carmen fixes the nickname Ines typed). Dev opens
  Raj's link "to check it", which locks Raj out until Maya runs
  `rotate-link`. Kenji makes himself a new link after losing his phone,
  and has to resubscribe his feed and calendar. Hosts read their guest list on the event page (and some
  download it as CSV).
* Ten people subscribe to their party calendar from the events page, in
  Apple Calendar (refreshes every few hours) or Google Calendar (once or
  twice a day). Their app polls the real .ics URL; new parties there count
  as noticing an invite, and a glance at the next few days shows changes,
  if the app has refreshed since.
* Plans change: the July BBQ is rained out and moved a week with
  `event edit`, and Marcus's birthday is called off with `event cancel`.
  Guests find out from the banner, their feed, the host's texts or Maya's
  mail merge to the people who said yes or maybe. Anyone who didn't hear
  shows up anyway.
* Every friend has a birthday party, plus one seasonal party a month.
  Hosts invite different sets of friends and partners; not everyone can go.
* Every page view, RSVP, comment and CLI command is real: it goes through
  the HTTP server or the party-time CLI, with the server's clock moved to the
  simulated moment first. Errors, 404s and blocked RSVPs are the server's.
* People's choices (who notices an invite, who says maybe, who gets a new
  phone) come from persona traits and a seeded RNG, so a run is repeatable.

Usage:
    python3 study/simulate_year.py            # builds, runs, writes study/out/
    python3 study/simulate_year.py --seed 7 --out /tmp/study-7

Outputs in --out: diary.jsonl (every action), metrics.json, survey.json,
report.md (summary tables and every survey response).
"""

from __future__ import annotations

import argparse
import fcntl
import heapq
import html
import http.cookiejar
import itertools
import json
import os
import random
import re
import shutil
import socket
import statistics
import subprocess
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
import xml.etree.ElementTree as ET
from collections import Counter, defaultdict
from dataclasses import dataclass, field
from datetime import date, datetime, timedelta, timezone
from pathlib import Path
from zoneinfo import ZoneInfo

REPO = Path(__file__).resolve().parent.parent
TZ = ZoneInfo("America/Chicago")
YEAR = 2027


# ---------------------------------------------------------------------------
# Personas
# ---------------------------------------------------------------------------

@dataclass
class Persona:
    key: str
    name: str
    birthday: tuple[int, int]          # (month, day)
    tech: int                          # 1-5 comfort with tech
    notice: str                        # "feed" | "weekly" | "text"
    respond_days: float                # mean delay from noticing to RSVPing
    flaky: float                       # chance a "yes" doesn't show / says maybe
    commenter: float                   # chance of commenting on an event
    host_detail: float                 # as host: wants to know *who* is coming
    pinger: float                      # as host: texts guests "check the site"
    keeps_link: float                  # still has the original text with the link
    friend: bool = True                # core friend (vs. partner / plus-one)
    partner: str | None = None
    weekday: int = 6                   # weekly checkers look on this weekday
    note: str = ""                     # one-line description for the report
    # Device events: date -> what happens to their browser cookie.
    device_events: dict[date, str] = field(default_factory=dict)
    # Subscribes to their party calendar: "apple" (refreshes every few
    # hours) or "google" (refreshes about once or twice a day), or None.
    calendar: str | None = None
    # Not imported by Maya: a host adds them on the site, typing this name
    # (which they may fix later on their Your link page).
    joins_later: bool = False
    typed_name: str | None = None


ADMIN = "maya"

PERSONAS = [
    Persona("maya", "Maya Lindqvist", (3, 14), 5, "feed", 0.2, 0.05, 0.4, 1.0, 0.9, 1.0,
            note="The group's organizer and party-time admin; runs the CLI on her home server."),
    Persona("theo", "Theo Brandt", (9, 18), 4, "feed", 0.5, 0.10, 0.7, 0.6, 0.8, 0.9,
            partner=None, note="Chatty, comments on everything; reads the Atom feed in his RSS app."),
    Persona("priya", "Priya Raman", (1, 27), 3, "weekly", 1.0, 0.05, 0.3, 0.9, 0.9, 0.8,
            partner="olu", weekday=6, note="Reliable yes-sayer; checks the site on Sunday evenings."),
    Persona("jonah", "Jonah Whitfield", (5, 2), 2, "text", 3.0, 0.35, 0.2, 0.3, 0.4, 0.3,
            note="Says maybe a lot; only looks when someone texts him. New phone in May.",
            device_events={date(YEAR, 5, 9): "new phone"}),
    Persona("ines", "Ines Carvalho", (11, 8), 4, "feed", 0.6, 0.05, 0.5, 1.0, 0.9, 0.9,
            partner="gus", note="Loves hosting; plans menus around the headcount."),
    Persona("marcus", "Marcus Bell", (10, 21), 2, "text", 6.0, 0.20, 0.1, 0.2, 0.3, 0.5,
            note="Rarely RSVPs, usually just shows up."),
    Persona("sofia", "Sofia Marchetti", (6, 30), 3, "weekly", 1.5, 0.10, 0.5, 0.8, 0.7, 0.8,
            partner="ana", weekday=2, note="Vegan; tells hosts about food privately. Checks the site Wednesdays."),
    Persona("kenji", "Kenji Mori", (8, 3), 5, "feed", 0.3, 0.05, 0.3, 0.7, 0.6, 1.0,
            partner="mei", note="Privacy-minded engineer; uses dark mode and the feed."),
    Persona("rosa", "Rosa Delgado", (4, 19), 1, "text", 2.0, 0.10, 0.3, 0.6, 0.5, 0.9,
            note="Least techy; browses in private mode, so always reopens her text link.",
            device_events={date(YEAR, 1, 1): "private browsing"}),
    Persona("ben", "Ben Okoro", (7, 12), 3, "weekly", 1.0, 0.10, 0.4, 0.7, 0.7, 0.6,
            partner="lena", weekday=0, note="Always wants to bring his partner Lena."),
    Persona("hannah", "Hannah Kim", (12, 4), 4, "feed", 0.8, 0.10, 0.4, 0.7, 0.8, 0.9,
            note="Moves two hours away in August; mostly declines after that."),
    Persona("dev", "Dev Patel", (2, 9), 3, "text", 2.5, 0.15, 0.2, 0.5, 0.5, 0.2,
            note="Switches between phone and a new work laptop from August.",
            device_events={date(YEAR, 8, 16): "new laptop"}),
    # Partners and plus-ones: invited now and then, not core friends.
    Persona("olu", "Olu Adeyemi", (1, 1), 3, "text", 2.0, 0.10, 0.1, 0.5, 0.5, 0.7, friend=False,
            partner="priya", note="Priya's partner."),
    Persona("gus", "Gus Hale", (1, 1), 2, "text", 3.0, 0.15, 0.1, 0.5, 0.5, 0.6, friend=False,
            partner="ines", note="Ines's partner."),
    Persona("ana", "Ana Ruiz", (1, 1), 4, "text", 1.5, 0.20, 0.2, 0.5, 0.5, 0.8, friend=False,
            partner="sofia", note="Sofia's partner."),
    Persona("mei", "Mei Chen", (1, 1), 4, "text", 1.0, 0.10, 0.1, 0.5, 0.5, 0.9, friend=False,
            partner="kenji", note="Kenji's partner."),
    Persona("lena", "Lena Novak", (1, 1), 3, "text", 1.5, 0.10, 0.3, 0.5, 0.6, 0.7, friend=False,
            partner="ben", note="Ben's partner."),
    Persona("sam", "Sam Rivera", (1, 1), 3, "text", 2.0, 0.25, 0.1, 0.5, 0.5, 0.5, friend=False,
            note="Theo's roommate; invited to the big parties."),
    # Newcomers a host adds by email from the party page during the year.
    Persona("carmen", "Carmen Ortiz", (1, 1), 3, "text", 1.0, 0.10, 0.2, 0.5, 0.5, 0.8, friend=False,
            joins_later=True, typed_name="Carm",
            note="Ines's sister, new in town; Ines adds her as \"Carm\"."),
    Persona("raj", "Raj Mehta", (1, 1), 4, "text", 1.5, 0.15, 0.1, 0.5, 0.5, 0.9, friend=False,
            joins_later=True, note="Dev's coworker; Dev adds him to his parties."),
    Persona("zoe", "Zoe Park", (1, 1), 3, "text", 1.5, 0.10, 0.2, 0.5, 0.5, 0.7, friend=False,
            joins_later=True, note="Hannah's new neighbor after the move."),
]
# Who subscribes to the calendar link on their events page, and with what.
CALENDAR_APPS = {
    "maya": "google", "theo": "apple", "priya": "apple", "ines": "google", "sofia": "apple",
    "kenji": "apple", "ben": "google", "hannah": "google", "dev": "google", "mei": "apple",
}
for _p in PERSONAS:
    _p.calendar = CALENDAR_APPS.get(_p.key)

# Hosts Maya lets create parties from day one (`guest allow-events`). Anyone
# else who texts her to create a party twice gets it after the second time.
INITIAL_CREATORS = ["ines", "theo"]

P = {p.key: p for p in PERSONAS}
FRIENDS = [p.key for p in PERSONAS if p.friend]
OUTSIDERS = [p.key for p in PERSONAS if not p.friend and not p.joins_later]
NEWCOMERS = [p.key for p in PERSONAS if p.joins_later]
# Which hosts' parties each newcomer is invited to (from the given month on).
NEWCOMER_HOSTS = {"carmen": ("ines", 6), "raj": ("dev", 1), "zoe": ("hannah", 8)}
# The host who opens a newcomer's link "to check it works" before sending
# it, claiming it themselves and locking the newcomer out.
LINK_TESTER = ("dev", "raj")
# Who makes themselves a new link mid-year, and why.
SELF_ROTATOR = ("kenji", date(YEAR, 6, 5), "left their phone in a cab")

SEASONAL = [
    # month, day, title, host keys, location, description
    (1, 16, "New Year Recovery Brunch", ["maya"], "Maya's place",
     "Pancakes, mimosas and **no resolutions talk**. Bring a board game."),
    (2, 13, "Chili Cook-off", ["ben", "lena"], "Ben & Lena's backyard",
     "Bring a pot of chili. Voting by bean count. Vegan entries welcome!"),
    (3, 13, "St. Patrick's Pub Quiz Night", ["theo"], "The Tipsy Fox",
     "Teams of four. Green optional, trivia mandatory."),
    (4, 17, "Spring Garden Planting Party", ["sofia"], "Sofia's community garden plot",
     "Gloves provided. Lunch after.\n\n- seedlings\n- compost\n- lemonade"),
    (5, 8, "Derby Day & Mint Juleps", ["priya", "olu"], "Priya & Olu's porch",
     "Hats encouraged. Small-stakes betting with jelly beans."),
    (6, 19, "Solstice Bonfire", ["kenji"], "Kenji's family cabin",
     "Longest day of the year. Sunset ~8:40pm. Bring a camp chair."),
    (7, 3, "Fourth of July BBQ", ["ines", "gus"], "Ines & Gus's backyard",
     "Burgers, veggie dogs, sparklers. Rain plan: TBD."),
    (8, 14, "Lake Day", ["hannah"], "Lake Carlyle, south beach",
     "Hannah's goodbye-to-the-neighborhood lake day. Sunscreen!"),
    (9, 18, "Apple Picking & Cider", ["dev"], "Eckert's Orchard",
     "Carpool from Dev's at 9am."),
    (10, 30, "Halloween Costume Party", ["theo", "jonah"], "Theo's apartment",
     "Costumes required. Prize for best group costume."),
    (11, 20, "Friendsgiving", ["ines"], "Ines & Gus's place",
     "Potluck. Sign up for a dish in the comments."),
    (12, 11, "Ugly Sweater Holiday Party", ["maya"], "Maya's place",
     "White elephant, $20 cap. Ugliest sweater wins."),
]


# ---------------------------------------------------------------------------
# Plumbing: the server, the CLI, HTTP with per-device cookies
# ---------------------------------------------------------------------------

def free_port() -> int:
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


class NoRedirect(urllib.request.HTTPRedirectHandler):
    pass


class Server:
    def __init__(self, binary: Path, workdir: Path):
        self.binary = binary
        self.workdir = workdir
        self.db = workdir / "study.duckdb"
        self.token_file = workdir / "admin.token"
        self.port = free_port()
        self.admin_port = free_port()
        self.base = f"http://127.0.0.1:{self.port}"
        self.admin_url = f"http://127.0.0.1:{self.admin_port}"
        libs = sorted(binary.parent.parent.glob("duckdb-download/*/v*"))
        self.env = dict(os.environ)
        if libs:
            self.env["DYLD_FALLBACK_LIBRARY_PATH"] = str(libs[-1])
            self.env["LD_LIBRARY_PATH"] = str(libs[-1])
        self.env["RUST_LOG"] = "warn"
        self.proc: subprocess.Popen | None = None
        self.cli_log: list[dict] = []

    def globals(self) -> list[str]:
        return [str(self.binary), "--db", str(self.db), "--public-url", self.base,
                "--admin-url", self.admin_url, "--admin-token-file", str(self.token_file)]

    def init(self, name: str, email: str) -> str:
        out = subprocess.run(self.globals() + ["init", "--name", name, "--email", email],
                             cwd=REPO, env=self.env, capture_output=True, text=True, check=True)
        return out.stdout

    def start(self):
        cmd = self.globals() + ["serve", "--listen", f"127.0.0.1:{self.port}",
                                "--admin-listen", f"127.0.0.1:{self.admin_port}",
                                "--timezone", "America/Chicago"]
        # Logs go to a file: an unread pipe would fill up and stall the server.
        self.log_file = open(self.workdir / "server.log", "w")
        self.proc = subprocess.Popen(cmd, cwd=REPO, env=self.env,
                                     stdout=self.log_file, stderr=subprocess.STDOUT)
        for _ in range(100):
            try:
                urllib.request.urlopen(self.base + "/css/style.css", timeout=1)
                if self.token_file.exists():
                    break
            except Exception:
                time.sleep(0.1)
        else:
            raise SystemExit("server didn't start; see " + str(self.workdir / "server.log"))
        self.token = self.token_file.read_text().strip()

    def stop(self):
        if self.proc:
            self.proc.terminate()
            self.proc.wait(timeout=10)

    def set_clock(self, when: datetime):
        req = urllib.request.Request(
            self.admin_url + "/clock",
            data=json.dumps({"at": when.astimezone(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")}).encode(),
            headers={"Authorization": f"Bearer {self.token}", "Content-Type": "application/json"},
            method="POST")
        urllib.request.urlopen(req, timeout=5).read()

    def admin_json(self, path: str):
        req = urllib.request.Request(self.admin_url + path,
                                     headers={"Authorization": f"Bearer {self.token}"})
        return json.loads(urllib.request.urlopen(req, timeout=5).read())

    def cli(self, *args: str, purpose: str) -> str:
        """Runs a CLI command the way Maya would type it, and records it."""
        out = subprocess.run(self.globals() + list(args), cwd=REPO, env=self.env,
                             capture_output=True, text=True)
        typed = "party-admin " + " ".join(
            a if re.fullmatch(r"[\w@.:/,-]+", a) else json.dumps(a) for a in args)
        self.cli_log.append({"command": args[0], "sub": args[1] if len(args) > 1 else "",
                             "purpose": purpose, "typed": typed,
                             "chars": len(typed), "ok": out.returncode == 0})
        if out.returncode != 0:
            raise RuntimeError(f"CLI failed: {typed}\n{out.stderr}")
        return out.stdout


class Device:
    """One browser: its own cookie jar."""

    def __init__(self, label: str):
        self.label = label
        self.reset()

    def reset(self):
        self.jar = http.cookiejar.CookieJar()
        self.opener = urllib.request.build_opener(urllib.request.HTTPCookieProcessor(self.jar))

    def has_cookie(self) -> bool:
        return any(c.name for c in self.jar)


# ---------------------------------------------------------------------------
# The simulation
# ---------------------------------------------------------------------------

@dataclass
class Event:
    key: str
    title: str
    kind: str                      # birthday | seasonal | surprise
    hosts: list[str]
    invitees: list[str]            # excluding hosts
    start: datetime                # local, aware
    end: datetime | None
    location: str
    description: str
    disruption: str | None = None  # "rain" | "cancel"
    honoree: str | None = None
    id: int | None = None
    requested_at: datetime | None = None
    created_at: datetime | None = None
    cancelled_at: datetime | None = None
    # A rain-out moves the party with `event edit`; these remember the plan.
    moved_at: datetime | None = None
    original_start: datetime | None = None
    # Bumped on every move, so callbacks scheduled for the old time are skipped.
    version: int = 0
    # The latest cancel/move, and who has heard about it.
    change: str | None = None      # "cancelled" | "moved"
    informed: set = field(default_factory=set)
    informed_how: dict = field(default_factory=dict)
    # Made by the host with the "Plan a party" form rather than by Maya.
    created_on_site: bool = False
    list_sent_at: datetime | None = None


class Sim:
    def __init__(self, server: Server, seed: int):
        self.s = server
        self.rng = random.Random(seed)
        self.queue: list = []
        self.seq = itertools.count()
        self.now = datetime(YEAR - 1, 12, 1, 9, tzinfo=TZ)
        self.diary: list[dict] = []
        self.http_log: list[dict] = []
        self.ids: dict[str, int] = {}
        self.links: dict[str, str] = {}
        self.feeds: dict[str, str] = {}
        self.devices: dict[str, Device] = {k: Device(f"{k}-phone") for k in P}
        self.has_opened_link: set[str] = set()
        self.events: list[Event] = []
        self.by_id: dict[int, Event] = {}
        # Per-guest, per-event state.
        self.noticed: dict[tuple[str, int], datetime] = {}
        self.rsvp: dict[tuple[str, int], str] = {}
        self.rsvp_history: list[dict] = []
        self.attended: dict[int, list[str]] = defaultdict(list)
        self.questions: list[dict] = []   # comments waiting for a host reply
        self.incidents: dict[str, Counter] = defaultdict(Counter)
        self.examples: dict[str, list[str]] = defaultdict(list)
        self.privacy_checks: list[dict] = []
        self.waits: dict[str, list[float]] = defaultdict(list)
        self.locked_out: set[str] = set()
        self.snapshots: list[int] = []
        self.guest_list_checked: set[tuple[str, int]] = set()
        # Calendar subscriptions: the URL each subscriber's app polls, when
        # it last did, and every check of what it got back.
        self.cal_url: dict[str, str] = {}
        self.cal_last_poll: dict[str, datetime] = {}
        self.calendar_checks: list[dict] = []
        self.calendar_app = Device("calendar app")
        # Guests Maya has let create parties, and how often each has had to
        # text her to create one (two requests and she gives them the form).
        self.can_create: set[str] = set()
        self.create_requests: Counter = Counter()
        self.form_checks: list[dict] = []
        # One-time links, the Your link page and self-service rotation.
        self.link_checks: list[dict] = []
        self.tested_links: set[str] = set()

    # ---- logging -----------------------------------------------------------

    def log(self, who: str, action: str, **detail):
        self.diary.append({"t": self.now.isoformat(timespec="minutes"), "who": who,
                           "action": action, **detail})

    def incident(self, who: str, kind: str, example: str | None = None):
        self.incidents[who][kind] += 1
        if example and example not in self.examples[(who, kind)]:
            self.examples[(who, kind)].append(example)

    # ---- scheduling --------------------------------------------------------

    def at(self, when: datetime, fn, *args):
        heapq.heappush(self.queue, (when, next(self.seq), fn, args))

    def run(self):
        started = time.time()
        month = (self.now.year, self.now.month)
        while self.queue:
            when, _, fn, args = heapq.heappop(self.queue)
            if when > self.now:
                self.now = when
            if (self.now.year, self.now.month) != month:
                month = (self.now.year, self.now.month)
            self.progress(started)
            self.s.set_clock(self.now)
            fn(*args)

    def progress(self, started: float):
        """One line per simulated month on stderr, so long runs show signs of life."""
        made = sum(1 for e in self.events if e.id)
        held = len(self.attended)
        print(f"    {self.now:%B %Y}: {made} parties created, {held} held, "
              f"{len(self.http_log)} HTTP requests, {len(self.s.cli_log)} CLI commands "
              f"({time.time() - started:.0f}s)", file=sys.stderr, flush=True)

    # ---- HTTP --------------------------------------------------------------

    def get(self, who: str, path: str) -> tuple[int, str]:
        return self.request(who, "GET", path)

    def post(self, who: str, path: str, form: dict) -> tuple[int, str]:
        return self.request(who, "POST", path, urllib.parse.urlencode(form).encode())

    def request(self, who: str, method: str, path: str, data: bytes | None = None,
                device: Device | None = None):
        dev = device or self.devices[who]
        req = urllib.request.Request(self.s.base + path, data=data, method=method)
        if data is not None:
            req.add_header("Content-Type", "application/x-www-form-urlencoded")
        t0 = time.perf_counter()
        try:
            with dev.opener.open(req, timeout=10) as resp:
                status, body = resp.status, resp.read().decode()
        except urllib.error.HTTPError as e:
            status, body = e.code, e.read().decode()
        ms = (time.perf_counter() - t0) * 1000
        route = re.sub(r"/\d+", "/{id}", re.sub(r"/(i|feed|calendar)/[0-9a-f]+", r"/\1/{token}", path))
        self.http_log.append({"route": f"{method} {route}", "status": status, "ms": ms,
                              "bytes": len(body)})
        return status, body

    # ---- access: getting a working cookie ---------------------------------

    def open_link(self, who: str, why: str) -> bool:
        status, body = self.get(who, "/i/" + self.links[who].rsplit("/", 1)[1])
        self.has_opened_link.add(who)
        self.log(who, "opened invite link", why=why, status=status)
        if status == 200 and "Welcome, " in body and 'aria-label="Your private link"' in body:
            self.claimed(who, body)
        if status == 200 and P[who].calendar and who not in self.cal_url:
            self.subscribe_calendar(who, body)
        return status == 200

    # ---- one-time links, the Your link page, renaming, rotating ------------

    def my_links(self, page: str) -> dict:
        """The link, feed and calendar addresses shown on a Your link page."""
        page = page.replace("&#x2f;", "/")
        link = re.search(r'value="([^"]*/i/[0-9a-f]{64})"', page)
        feed = re.search(r'href="([^"]*/feed/[0-9a-f]{64})"', page)
        cal = re.search(r'value="([^"]*/calendar/[0-9a-f]{64}\.ics)"', page)
        return {"link": link and link.group(1), "feed": feed and feed.group(1), "calendar": cal and cal.group(1)}

    def still_works(self, url: str) -> bool:
        status, _ = self.request("nobody", "GET", urllib.parse.urlsplit(url).path, device=Device("throwaway"))
        return status == 200

    def claimed(self, who: str, page: str):
        """A host-added guest opened their one-time link and got their own."""
        old = self.links[who]
        new = self.my_links(page)
        self.link_checks.append({"check": "the first open swaps in a link the host never saw",
                                 "passed": bool(new["link"]) and new["link"] != old and not self.still_works(old)})
        self.links[who] = new["link"] or old
        if new["feed"]:
            self.feeds[who] = new["feed"]
        self.incident(who, "claimed their link")
        self.log(who, "claimed their link and landed on Your link")
        p = P[who]
        if p.typed_name and p.typed_name != p.name:
            self.at(self.now + timedelta(minutes=self.rng.randint(2, 30)), self.rename_self, who)

    def rename_self(self, who: str):
        if not self.ensure_access(who, "fix their name"):
            return
        status, page = self.post(who, "/me/name", {"name": P[who].name})
        self.link_checks.append({"check": "a host-added guest can fix their name",
                                 "passed": status == 200 and f"see you as {P[who].name}" in html.unescape(page)})
        self.incident(who, "fixed their name")
        self.log(who, "fixed the name the host typed", was=P[who].typed_name, now=P[who].name)

    def self_rotate(self, who: str, why: str):
        """Makes themselves a new link from the Your link page (and double-clicks)."""
        if not self.ensure_access(who, "make a new link"):
            return
        old = {"link": self.links[who], "feed": self.feeds[who], "calendar": self.cal_url.get(who)}
        status, page = self.post(who, "/me/rotate", {})
        new = self.my_links(page)
        self.link_checks.append({"check": "a guest can make themselves a new link",
                                 "passed": status == 200 and bool(new["link"]) and new["link"] != old["link"]})
        status2, page2 = self.post(who, "/me/rotate", {})
        self.link_checks.append({"check": "a second new link within 5 minutes is refused",
                                 "passed": status2 == 422 and "You can make another in" in html.unescape(page2)})
        self.link_checks.append({"check": "the old link, feed and calendar addresses stop working",
                                 "passed": not any(self.still_works(u) for u in old.values() if u)})
        self.links[who] = new["link"] or self.links[who]
        if new["feed"]:
            self.feeds[who] = new["feed"]
        if who in self.cal_url and new["calendar"]:
            self.cal_url[who] = new["calendar"]
            self.incident(who, "resubscribed after a new link")
        self.incident(who, "made themselves a new link")
        self.log(who, "made themselves a new link", why=why)

    # ---- calendar subscriptions -------------------------------------------

    def subscribe_calendar(self, who: str, events_page: str):
        """Subscribes from the link on the events page: Apple users tap the
        webcal:// link, Google users paste the address from the box."""
        page = events_page.replace("&#x2f;", "/")
        if P[who].calendar == "apple":
            m = re.search(r'href="webcal://([^"]+\.ics)"', page)
            url = "http://" + m.group(1) if m else None
        else:
            m = re.search(r'value="(http[^"]+\.ics)"', page)
            url = m.group(1) if m else None
        self.calendar_checks.append({"check": "events page offers a calendar link", "passed": url is not None})
        if not url:
            return
        self.cal_url[who] = url
        self.incident(who, "subscribed to calendar")
        self.log(who, f"subscribed in {P[who].calendar} calendar")
        self.at(self.now + timedelta(minutes=self.rng.randint(5, 60)), self.poll_calendar, who)

    def poll_calendar(self, who: str):
        """The calendar app refreshes; the person glances at it now and then."""
        # Calendar apps send no cookies: only the token in the URL.
        path = urllib.parse.urlsplit(self.cal_url[who]).path
        status, ics = self.request(who, "GET", path, device=self.calendar_app)
        self.cal_last_poll[who] = self.now
        if status == 200:
            self.check_calendar(who, ics)
        hours = 6 if P[who].calendar == "apple" else self.rng.uniform(12, 24)
        nxt = self.now + timedelta(hours=hours)
        if nxt.year <= YEAR:
            self.at(nxt, self.poll_calendar, who)

    def check_calendar(self, who: str, ics: str):
        lines = ics.split("\r\n")
        self.calendar_checks.append({"check": "calendar is well-formed (CRLF, lines of 75 octets or less)",
                                     "passed": "\n" not in ics.replace("\r\n", "")
                                     and all(len(l.encode()) <= 75 for l in lines)})
        shown: dict[int, dict] = {}
        for block in ics.replace("\r\n ", "").split("BEGIN:VEVENT")[1:]:
            props = dict(l.split(":", 1) for l in block.split("\r\n") if ":" in l)
            m = re.match(r"party-(\d+)@", props.get("UID", ""))
            if m:
                shown[int(m.group(1))] = props
        for ev in self.events:
            if not ev.id:
                continue
            invited = who in ev.invitees or who in ev.hosts
            if ev.honoree == who and not invited:
                self.privacy_checks.append({"check": f"surprise party absent from {P[who].name}'s calendar",
                                            "passed": ev.id not in shown})
                continue
            if not invited:
                continue
            props = shown.get(ev.id)
            if props is None:
                self.calendar_checks.append({"check": "every invitation is in the calendar", "passed": False})
                continue
            start_utc = ev.start.astimezone(timezone.utc).strftime("%Y%m%dT%H%M%SZ")
            self.calendar_checks.append({"check": "calendar times match the site",
                                         "passed": props.get("DTSTART") == start_utc})
            cancelled = props.get("STATUS") == "CANCELLED"
            self.calendar_checks.append({"check": "cancellations show in the calendar",
                                         "passed": cancelled == bool(ev.cancelled_at)})
            if self.over(ev):
                continue
            # A new party in the calendar is how some people notice invites.
            if (who, ev.id) not in self.noticed and not ev.cancelled_at and who in ev.invitees:
                self.notice(who, ev, "calendar app")
            # They look at the coming days' plans, and see what changed.
            planned = ev.original_start or ev.start
            if ev.change and who not in ev.informed and planned - self.now < timedelta(days=3):
                self.learn_change(who, ev, "calendar app")

    def calendar_was_stale(self, who: str, changed_at: datetime | None) -> bool:
        """They subscribe, but their app hadn't refreshed since the change."""
        return who in self.cal_url and changed_at is not None and self.cal_last_poll.get(who, changed_at) <= changed_at

    def ensure_access(self, who: str, purpose: str) -> bool:
        """Gets `who` onto /events. Returns False if they're stuck for now."""
        p = P[who]
        if who in self.locked_out or who not in self.links:
            return False
        if p.device_events.get(date(YEAR, 1, 1)) == "private browsing":
            # Every visit starts cookieless; Rosa reopens the text each time.
            self.devices[who].reset()
            self.incident(who, "reopened text link")
            return self.open_link(who, "private browsing: no cookie")
        if not self.devices[who].has_cookie():
            if who not in self.has_opened_link:
                return self.open_link(who, "first visit")
            # They had a cookie once: new device. Try /events first, as they would.
            status, _ = self.get(who, "/events")
            self.log(who, "visited /events on a new device", status=status)
            if status == 404:
                self.incident(who, "lost access",
                              f"got a 404 'not found' page on their {self.devices[who].label} with no hint what to do")
                if self.rng.random() < p.keeps_link:
                    self.incident(who, "dug up old text")
                    return self.open_link(who, "found the old text")
                self.ask_admin_for_link(who)
                return False
        return True

    def ask_admin_for_link(self, who: str):
        self.locked_out.add(who)
        self.log(who, "texted Maya: 'the party site says not found??'")
        delay = self.admin_delay()
        self.at(self.now + delay, self.admin_resends_link, who, self.now)

    def admin_resends_link(self, who: str, asked: datetime):
        out = self.s.cli("guest", "list", purpose=f"look up {P[who].name}'s link")
        assert self.links[who] in out
        self.waits["link resend"].append((self.now - asked).total_seconds() / 3600)
        self.log(ADMIN, "texted a link back", to=who, waited_h=round((self.now - asked).total_seconds() / 3600, 1))
        self.incident(ADMIN, "resent a link")
        self.locked_out.discard(who)
        self.at(self.now + timedelta(minutes=self.rng.randint(5, 240)), self.recover, who)

    def recover(self, who: str):
        self.open_link(who, "Maya re-sent it")
        # Catch up on whatever they missed meanwhile.
        for ev in self.events:
            if ev.id and who in ev.invitees and (who, ev.id) not in self.noticed and not self.over(ev):
                self.notice(who, ev, "caught up after getting back in")

    def admin_delay(self, urgent: bool = False) -> timedelta:
        r = self.rng.random()
        if urgent:
            # "Maya, it's pouring!": she answers fast unless she's away.
            if r < 0.7:
                return timedelta(hours=self.rng.uniform(0.2, 2))
            if r < 0.95:
                return timedelta(hours=self.rng.uniform(2, 8))
            return timedelta(hours=self.rng.uniform(8, 20))
        busy = self.now.month in (4, 11, 12)
        if r < (0.45 if busy else 0.6):
            return timedelta(hours=self.rng.uniform(1, 8))
        if r < 0.9:
            return timedelta(hours=self.rng.uniform(12, 48))
        return timedelta(days=self.rng.uniform(2.5, 5))

    # ---- the device events -------------------------------------------------

    def device_event(self, who: str, what: str):
        self.devices[who].reset()
        self.devices[who].label = what.split()[-1]
        self.log(who, f"got a {what}" if what.startswith("new") else what)

    # ---- people ------------------------------------------------------------

    def setup_people(self):
        maya = P[ADMIN]
        self.log(ADMIN, "ran init", output=self.s.init(maya.name, email_for(maya)).strip())
        self.s.start()
        self.s.set_clock(self.now)
        for g in (x["guest"] for x in self.s.admin_json("/guests")):
            if g["name"] == maya.name:
                self.ids[ADMIN], self.links[ADMIN], self.feeds[ADMIN] = g["guest_id"], g["link"], g["feed"]
        # Maya pastes the group from her contacts into a CSV and imports it.
        people = self.s.workdir / "friends.csv"
        people.write_text("name,email\n" + "".join(
            f"{p.name},{email_for(p)}\n" for p in PERSONAS if p.key != ADMIN and not p.joins_later))
        out = self.s.cli("guest", "import", str(people), purpose="add the whole group")
        self.log(ADMIN, "imported the group", guests=out.count(" (new guest"))
        people.unlink()
        for g in (x["guest"] for x in self.s.admin_json("/guests")):
            for p in PERSONAS:
                if g["name"] == p.name:
                    self.ids[p.key], self.links[p.key], self.feeds[p.key] = g["guest_id"], g["link"], g["feed"]
        assert len(self.ids) == len(PERSONAS) - len(NEWCOMERS), "import didn't create everyone"
        # Everyone gets their link once, by email, from an export.
        welcome = self.s.workdir / "welcome.csv"
        self.s.cli("guest", "export", "-o", str(welcome), purpose="mail merge: welcome links")
        merged = welcome.read_text()
        welcome.unlink()
        assert all(self.links[k] in merged for k in self.ids), "export is missing links"
        self.incident(ADMIN, "sent a mail merge")
        self.log(ADMIN, "mail-merged everyone their link", to=len(self.ids) - 1)
        # `init` already lets Maya create parties; she lets her keenest hosts too.
        self.can_create.add(ADMIN)
        for k in INITIAL_CREATORS:
            self.allow_events(k, "loves hosting")
        self.open_link(ADMIN, "admin's own link")
        who, day, why = SELF_ROTATOR
        self.at(datetime(day.year, day.month, day.day, 9, tzinfo=TZ), self.self_rotate, who, why)
        for k, p in P.items():
            if p.joins_later:
                continue
            for d, what in p.device_events.items():
                if what != "private browsing":
                    self.at(datetime(d.year, d.month, d.day, 12, tzinfo=TZ), self.device_event, k, what)
            if p.notice == "feed":
                # Feed readers subscribe once, then their reader polls daily.
                self.incident(k, "subscribed to feed")
                self.at(self.now + timedelta(days=1, hours=self.rng.uniform(0, 8)), self.poll_feed, k)
            elif p.notice == "weekly":
                first = self.now + timedelta(days=(p.weekday - self.now.weekday()) % 7)
                self.at(first.replace(hour=19, minute=self.rng.randint(0, 59)), self.weekly_check, k)

    # ---- the calendar ------------------------------------------------------

    def plan_year(self):
        events: list[Event] = []
        for m, d, title, hosts, loc, desc in SEASONAL:
            start = saturdayish(date(YEAR, m, d), 18 if m not in (4, 9, 1) else 11)
            invitees = [f for f in FRIENDS if f not in hosts and self.rng.random() < 0.9]
            for f in list(invitees) + hosts:
                partner = P[f].partner
                if partner and partner not in hosts and partner not in invitees and self.rng.random() < 0.7:
                    invitees.append(partner)
            if "sam" not in invitees and self.rng.random() < 0.6:
                invitees.append("sam")
            events.append(Event(f"seasonal-{m}", title, "seasonal", hosts, invitees, start,
                                start + timedelta(hours=5), loc, desc,
                                disruption="rain" if m == 7 else None))
        for k in FRIENDS:
            p = P[k]
            start = saturdayish(date(YEAR, *p.birthday), 19)
            if k == "theo":
                # A surprise party: Theo must not see it anywhere.
                hosts = ["ines", "priya"]
                invitees = [f for f in FRIENDS if f not in hosts + ["theo"]] + ["sam", "olu", "gus"]
                events.append(Event(f"birthday-{k}", "Theo's Surprise 30th 🤫", "surprise", hosts,
                                    invitees, start, start + timedelta(hours=4), "The Tipsy Fox, back room",
                                    "**Do not tell Theo.** Arrive by 7:30, he gets there at 8.",
                                    honoree="theo"))
                continue
            close = [f for f in FRIENDS if f != k and self.rng.random() < 0.7]
            if p.partner and self.rng.random() < 0.6:
                hosts = [k, p.partner]
            else:
                hosts = [k]
            for f in list(close):
                if P[f].partner and P[f].partner not in hosts and self.rng.random() < 0.4:
                    close.append(P[f].partner)
            events.append(Event(f"birthday-{k}", f"{p.name.split()[0]}'s Birthday", "birthday", hosts,
                                close, start,
                                None if self.rng.random() < 0.2 else start + timedelta(hours=4),
                                self.rng.choice(["The Tipsy Fox", f"{p.name.split()[0]}'s place",
                                                 "Lucky Lane Bowling", "Sakura Garden (karaoke room 3)"]),
                                "Come celebrate! 🎂", honoree=k,
                                disruption="cancel" if k == "marcus" else None))
        for k, (host, from_month) in NEWCOMER_HOSTS.items():
            for ev in events:
                if host in ev.hosts and ev.start.month >= from_month and k not in ev.invitees:
                    ev.invitees.append(k)
        events.sort(key=lambda e: e.start)
        for ev in events:
            lead = timedelta(days=self.rng.uniform(16, 35))
            self.at(max(ev.start - lead, self.now + timedelta(hours=1)), self.host_plans, ev)
        self.events = events

    def over(self, ev: Event) -> bool:
        return self.now >= (ev.end or ev.start)

    # ---- creating an event -------------------------------------------------

    def host_plans(self, ev: Event):
        host = ev.hosts[0]
        ev.requested_at = self.now
        if ADMIN in ev.hosts:
            self.log(host, "decided to throw a party", event=ev.title)
            self.create(ev)
        elif host in self.can_create:
            self.create_on_site(ev)
        else:
            self.ask_admin_to_create(ev)

    def ask_admin_to_create(self, ev: Event):
        host = ev.hosts[0]
        self.log(host, "texted Maya to set up their party", event=ev.title, guests=len(ev.invitees))
        self.incident(host, "asked admin to create event")
        self.create_requests[host] += 1
        self.at(self.now + self.admin_delay(), self.create, ev)

    def allow_events(self, who: str, why: str):
        out = self.s.cli("guest", "allow-events", str(self.ids[who]), purpose=f"let {P[who].name} create parties")
        assert "can now create parties" in out, out
        self.can_create.add(who)
        self.incident(who, "was allowed to create parties")
        self.incident(ADMIN, "let a friend create parties")
        self.log(ADMIN, "let a friend create parties", friend=who, why=why)

    def create_on_site(self, ev: Event):
        """The host fills in the "Plan a party" form, invites their guests
        from its page, and texts Maya only to add a co-host."""
        host = ev.hosts[0]
        if not self.ensure_access(host, "plan a party"):
            self.ask_admin_to_create(ev)
            return
        _, events_page = self.get(host, "/events")
        has_button = "/events/new" in events_page.replace("&#x2f;", "/")
        status, _ = self.get(host, "/events/new")
        if not has_button or status != 200:
            self.incident(host, "couldn't find the Plan a party form")
            self.ask_admin_to_create(ev)
            return
        fields = {"title": ev.title, "starts": ev.start.strftime("%Y-%m-%dT%H:%M"),
                  "ends": ev.end.strftime("%Y-%m-%dT%H:%M") if ev.end else "",
                  "location": ev.location, "description": ev.description}
        # A classic slip: an 11 o'clock end entered as 11 AM.
        if ev.end and P[host].tech <= 4 and self.rng.random() < 0.3:
            slip = dict(fields, ends=(ev.end - timedelta(hours=12)).strftime("%Y-%m-%dT%H:%M"))
            status, page = self.post(host, "/events/new", slip)
            caught = status == 422 and "has to end after it starts" in page and ev.title in html.unescape(page)
            self.form_checks.append({"check": "the form catches an end before the start", "passed": caught})
            self.incident(host, "form caught a mistake")
            self.log(host, "the form caught an end time before the start", event=ev.title, status=status)
        status, page = self.post(host, "/events/new", fields)
        m = re.search(r'<article id="event-(\d+)"', page)
        if status != 200 or not m:
            self.incident(host, "couldn't create a party", f"the form failed for {ev.title}")
            self.ask_admin_to_create(ev)
            return
        ev.id, ev.created_at, ev.created_on_site = int(m.group(1)), self.now, True
        self.by_id[ev.id] = ev
        self.form_checks.append({"check": "a new party says only the host is invited so far",
                                     "passed": "Only you" in page and "Hosted by you" in page})
        self.noticed[(host, ev.id)] = self.now
        self.rsvp[(host, ev.id)] = "yes"
        self.incident(host, "hosted")
        self.incident(host, "created a party on the site")
        self.log(host, "created their party on the site", event=ev.title, id=ev.id)
        if len(ev.hosts) > 1:
            ev.list_sent_at = self.now
            self.log(host, "texted Maya to add a co-host", event=ev.title)
            self.at(self.now + self.admin_delay(), self.admin_adds_cohosts, ev)
        self.at(self.now + timedelta(minutes=self.rng.randint(5, 120)), self.host_invites, ev)

    def admin_adds_cohosts(self, ev: Event):
        """Only Maya can add a co-host to a party a guest made."""
        for co in ev.hosts[1:]:
            out = self.s.cli("host", "add", "--event", str(ev.id), "--guest", str(self.ids[co]),
                             purpose=f"add co-host {P[co].name} to {ev.title}")
            assert "now hosts" in out, out
            self.noticed[(co, ev.id)] = self.now
            self.rsvp[(co, ev.id)] = "yes"
            if P[co].friend:
                self.incident(co, "hosted")
        wait = (self.now - ev.list_sent_at).total_seconds() / 3600
        self.waits["co-host added (site-made parties)"].append(wait)
        if wait > 24:
            self.incident(ev.hosts[0], "waited on admin",
                          f"waited {wait / 24:.1f} days for Maya to add my co-host to {ev.title}")

    def host_invites(self, ev: Event, attempt: int = 0):
        """The host types their guests into "Invite people" on the party's
        page: emails for people on the site, names too for newcomers."""
        host = ev.hosts[0]
        if not self.ensure_access(host, "invite guests"):
            if attempt < 3:
                self.at(self.now + timedelta(days=1), self.host_invites, ev, attempt + 1)
            else:
                self.incident(host, "couldn't invite anyone", f"couldn't get in to invite people to {ev.title}")
            return
        new = [g for g in ev.invitees if g not in self.ids]

        def line(g: str, with_name: bool) -> str:
            name = P[g].typed_name or P[g].name
            return f"{name} <{email_for(P[g])}>" if with_name else email_for(P[g])

        lines = [line(g, g in new or self.rng.random() < 0.5) for g in ev.invitees]
        # A newcomer typed without a name: the box asks for it.
        if new and P[host].tech <= 3 and self.rng.random() < 0.5:
            slip = [line(g, g not in new[:1] and (g in new or self.rng.random() < 0.5)) for g in ev.invitees]
            status, page = self.post(host, f"/events/{ev.id}/invite", {"people": "\n".join(slip)})
            self.form_checks.append({"check": "the invite box asks for a newcomer's name",
                                     "passed": status == 422 and "isn't on the site yet" in html.unescape(page)})
            self.incident(host, "invite box caught a mistake")
        status, page = self.post(host, f"/events/{ev.id}/invite", {"people": "\n".join(lines)})
        if status != 200:
            self.incident(host, "couldn't invite anyone", f"the invite box failed for {ev.title}")
            return
        page_u = html.unescape(page.replace("&#x2f;", "/"))
        shown = dict((m.group(1), m.group(2)) for m in re.finditer(
            r'<span[^>]*>([^<]+@[^<]+)</span><br />\s*<input type="text" readonly value="([^"]+)"', page_u))
        self.form_checks.append({"check": "hosts see links only for newcomers",
                                 "passed": set(shown) == {email_for(P[g]) for g in new}
                                 and not any(self.links[g] in page_u for g in ev.invitees if g in self.ids)})
        for g in new:
            self.register_newcomer(g, host, shown.get(email_for(P[g])))
        self.incident(host, "invited guests on the site")
        self.log(host, "invited guests from the party page", event=ev.title, guests=len(ev.invitees), new=len(new))
        self.invite_and_schedule(ev, by_host=True)

    def register_newcomer(self, g: str, host: str, link: str | None):
        for x in (x["guest"] for x in self.s.admin_json("/guests")):
            if x["email"] == email_for(P[g]):
                self.ids[g], self.feeds[g] = x["guest_id"], x["feed"]
        assert link and g in self.ids, f"newcomer {g} wasn't created"
        self.incident(host, "added someone new")
        self.at(self.now + timedelta(minutes=self.rng.randint(5, 240)), self.host_sends_link, host, g, link)

    def host_sends_link(self, host: str, g: str, link: str):
        if (host, g) == LINK_TESTER and g not in self.tested_links:
            # "Let me just check it works..." That claims it as the host.
            self.tested_links.add(g)
            status, page = self.get(host, urllib.parse.urlsplit(link).path)
            self.link_checks.append({"check": "a host opening a newcomer's link claims it",
                                     "passed": status == 200 and f"Welcome, {P[g].typed_name or P[g].name}" in html.unescape(page)})
            self.devices[host].reset()  # Their browser is now signed in as the newcomer.
            self.incident(host, "opened a newcomer's link first",
                          f"opened {P[g].name.split()[0]}'s link to check it, which signed me in as them and locked them out")
            self.log(host, "opened the newcomer's link before sending it", newcomer=g)
        self.log(host, "texted the newcomer their link", to=g)
        self.at(self.now + timedelta(hours=self.rng.expovariate(1 / 4)), self.newcomer_opens, g, link)

    def newcomer_opens(self, g: str, link: str):
        self.links[g] = link
        if self.open_link(g, "the host's text"):
            for ev in self.events:
                if ev.id and g in ev.invitees and (g, ev.id) not in self.noticed and not self.over(ev):
                    self.notice(g, ev, "the host's text with their link")
            return
        self.link_checks.append({"check": "a link someone else claimed shows not-found", "passed": True})
        self.incident(g, "locked out by the host", "the link the host sent me said 'not found': the host had opened it first")
        self.log(g, "texted the host: 'your link says not found'")
        self.at(self.now + timedelta(hours=self.rng.uniform(1, 6)) + self.admin_delay(), self.admin_rotates_for, g)

    def admin_rotates_for(self, g: str):
        out = self.s.cli("rotate-link", "--guest", str(self.ids[g]), purpose=f"fix {P[g].name}'s claimed link")
        new = re.search(r"\n(http\S+/i/[0-9a-f]{64})", out).group(1)
        self.incident(ADMIN, "rotated a link a host had claimed")
        self.log(ADMIN, "rotated a newcomer's link and texted it to them", to=g)
        self.at(self.now + timedelta(hours=self.rng.expovariate(1 / 3)), self.newcomer_reopens, g, new)

    def newcomer_reopens(self, g: str, link: str):
        self.links[g] = link
        ok = self.open_link(g, "Maya's new link")
        self.link_checks.append({"check": "the admin's rotate-link gets a locked-out newcomer back in", "passed": ok})
        for ev in self.events:
            if ev.id and g in ev.invitees and (g, ev.id) not in self.noticed and not self.over(ev):
                self.notice(g, ev, "caught up after getting back in")

    def create(self, ev: Event):
        args = ["event", "add", "--title", ev.title, "--when", ev.start.strftime("%Y-%m-%d %H:%M"),
                "--location", ev.location, "--description", ev.description]
        if ev.end:
            args += ["--ends", ev.end.strftime("%Y-%m-%d %H:%M")]
        for h in ev.hosts:
            args += ["--host", str(self.ids[h])]
        out = self.s.cli(*args, purpose=f"create {ev.title}")
        ev.id = int(re.search(r"Created event (\d+)", out).group(1))
        ev.created_at = self.now
        self.by_id[ev.id] = ev
        if ev.requested_at and ADMIN not in ev.hosts:
            wait = (self.now - ev.requested_at).total_seconds() / 3600
            self.waits["event creation"].append(wait)
            for h in ev.hosts:
                if P[h].friend:
                    self.incident(h, "hosted")
                    if wait > 24:
                        self.incident(h, "waited on admin",
                                      f"waited {wait / 24:.1f} days for Maya to post {ev.title}")
        else:
            self.incident(ADMIN, "hosted")
        # After two requests, Maya gives them the form instead.
        host = ev.hosts[0]
        if host != ADMIN and host not in self.can_create and self.create_requests[host] >= 2:
            self.allow_events(host, "asked me to create two parties")
        if ADMIN in ev.hosts:
            self.invite_and_schedule(ev)
        else:
            # Maya texts them it's up; they invite their own guests.
            for h in ev.hosts:
                self.noticed[(h, ev.id)] = self.now
                self.rsvp[(h, ev.id)] = "yes"
            self.at(self.now + timedelta(hours=self.rng.uniform(1, 24)), self.host_invites, ev)

    def invite_and_schedule(self, ev: Event, by_host: bool = False):
        """Invites the guest list (Maya imports it for her own parties; hosts
        already did it on the site), then everything that follows."""
        if ev.invitees and not by_host:
            invite_csv = self.s.workdir / "invite.csv"
            invite_csv.write_text("name,email\n" + "".join(
                f"{P[g].name},{email_for(P[g])}\n" for g in ev.invitees))
            out = self.s.cli("guest", "import", str(invite_csv), "--event", str(ev.id),
                             purpose=f"invite {len(ev.invitees)} guests to {ev.title}")
            invite_csv.unlink()
            assert f"{len(ev.invitees)} newly invited" in out, out
        if not by_host:
            self.log(ADMIN, "created event and imported its guest list", event=ev.title, id=ev.id,
                     guests=len(ev.invitees))
        days_left = (ev.start - self.now).total_seconds() / 86400
        if days_left < 10:
            for h in ev.hosts:
                self.incident(h, "short notice", f"{ev.title} only went up {days_left:.0f} days before")
        # Hosts get the event via their own state.
        for h in ev.hosts:
            self.noticed[(h, ev.id)] = self.now
            self.rsvp[(h, ev.id)] = "yes"
        # Maya typed the invite herself, so she knows about it already.
        if ADMIN in ev.invitees:
            self.at(self.now + timedelta(minutes=5), self.notice, ADMIN, ev, "created it herself")
        # First-timers need their link: Maya mail-merges it from an export.
        first_timers = [g for g in ev.invitees if g not in self.has_opened_link and g != ADMIN
                        and not P[g].joins_later]
        if first_timers and not by_host:
            self.at(self.now + timedelta(minutes=self.rng.randint(10, 300)),
                    self.mail_merge, ev, first_timers, "invite")
        # The host tells people to check the site (or doesn't).
        host = ev.hosts[0]
        if self.rng.random() < P[host].pinger:
            self.at(self.now + timedelta(hours=self.rng.uniform(1, 30)), self.host_ping, ev, "invite")
        # A reminder a few days out, from conscientious hosts.
        if self.rng.random() < P[host].pinger * 0.6:
            self.at(ev.start - timedelta(days=3, hours=-2), self.host_ping, ev, "reminder")
        # Hosts check on things before the party.
        self.at(self.now + timedelta(days=self.rng.uniform(5, 9)), self.host_checks, ev, host)
        for days in (5, 2):
            self.at(ev.start - timedelta(days=days, hours=self.rng.uniform(-6, 6)),
                    self.host_checks, ev, host)
        self.at((ev.end or ev.start + timedelta(hours=4)) + timedelta(hours=1), self.party_happens, ev, ev.version)
        if ev.disruption == "cancel":
            self.at(ev.start - timedelta(hours=self.rng.uniform(18, 30)), self.cancel, ev)
        if ev.disruption == "rain":
            self.at(ev.start - timedelta(hours=5), self.rain_out, ev)

    def mail_merge(self, ev: Event, recipients: list[str], why: str):
        """Maya exports the guest list (with links) and mail-merges an email
        to `recipients`: an invitation, or news of a cancellation or move."""
        path = self.s.workdir / "merge.csv"
        self.s.cli("guest", "export", "--event", str(ev.id), "-o", str(path),
                   purpose=f"mail merge: {why} for {ev.title}")
        merged = path.read_text()
        path.unlink()  # The links are logins; she doesn't keep the file around.
        for g in recipients:
            assert self.links[g] in merged and email_for(P[g]) in merged, f"{g} missing from export"
        self.incident(ADMIN, "sent a mail merge")
        self.log(ADMIN, f"mail-merged {why} emails", event=ev.title, to=len(recipients))
        for g in recipients:
            self.at(self.now + self.email_delay(g), self.read_email, g, ev, why)

    def email_delay(self, who: str) -> timedelta:
        p = P[who]
        mean_h = 20 if p.tech <= 2 else 8 if p.notice == "text" else 4
        return timedelta(hours=self.rng.expovariate(1 / mean_h))

    def read_email(self, who: str, ev: Event, why: str):
        if why == "invite":
            self.notice(who, ev, "Maya's email with their link")
        elif ev.change == why and who not in ev.informed and not self.over(ev):
            self.learn_change(who, ev, "Maya's email")

    def host_ping(self, ev: Event, why: str):
        if ev.cancelled_at:
            return
        self.log(ev.hosts[0], f"texted guests ({why})", event=ev.title)
        for g in ev.invitees:
            if P[g].notice == "text" and (g, ev.id) not in self.noticed:
                self.at(self.now + timedelta(hours=self.rng.expovariate(1 / 10)), self.notice, g, ev,
                        f"host's {why} text")

    # ---- noticing invitations ---------------------------------------------

    def poll_feed(self, who: str):
        status, body = self.request(who, "GET", "/feed/" + self.feeds[who].rsplit("/", 1)[1])
        if status == 200:
            entries = parse_feed(body)
            seen_ids = {int(m.group(1)) for href, _, _ in entries
                        if (m := re.search(r"/events/(\d+)", href or ""))}
            for ev in self.events:
                if ev.id not in seen_ids:
                    continue
                if who in ev.invitees and (who, ev.id) not in self.noticed and not self.over(ev) \
                        and not ev.cancelled_at:
                    self.notice(who, ev, "feed reader")
            for href, title, _ in entries:
                m = re.search(r"/events/(\d+)", href or "")
                ev = self.by_id.get(int(m.group(1))) if m else None
                if ev and ev.change and who in ev.invitees and who not in ev.informed and not self.over(ev) \
                        and re.match(r"(Cancelled|New time|New place): ", title):
                    self.learn_change(who, ev, "feed reader")
                if ev.honoree == who and who not in ev.invitees + ev.hosts:
                    self.privacy_checks.append({"check": f"{P[who].name} can't see their surprise party in the feed",
                                                "passed": False})
            text = "\n".join(f"{t}\n{s}" for _, t, s in entries)
            self.feed_comments(who, text)
        tomorrow = (self.now + timedelta(days=1)).replace(hour=8, minute=self.rng.randint(0, 59))
        if tomorrow.year <= YEAR:
            self.at(tomorrow, self.poll_feed, who)

    def feed_comments(self, who: str, text: str):
        """Hosts who read the feed see questions and answer them promptly."""
        for q in self.questions:
            if q["answered"] or q.get("queued") or who not in q["event"].hosts:
                continue
            if q["text"][:40] in text:
                q["queued"] = True
                self.at(self.now + timedelta(hours=self.rng.uniform(0.5, 6)), self.answer, q, who, "feed")

    def weekly_check(self, who: str):
        if self.ensure_access(who, "weekly check"):
            status, body = self.get(who, "/events")
            for ev in self.events:
                if ev.id and who in ev.invitees and f'id="event-{ev.id}"' in body:
                    if (who, ev.id) not in self.noticed and not self.over(ev) and not ev.cancelled_at:
                        self.notice(who, ev, "weekly check of the site")
                    card = re.search(rf'id="event-{ev.id}".*?</article>', body, re.S)
                    if ev.change and who not in ev.informed and not self.over(ev) \
                            and card and "event-banner-" in card.group(0):
                        self.learn_change(who, ev, "the banner on their weekly look")
        nxt = self.now + timedelta(days=7)
        if nxt.year <= YEAR:
            self.at(nxt.replace(minute=self.rng.randint(0, 59)), self.weekly_check, who)

    def notice(self, who: str, ev: Event, how: str):
        if (who, ev.id) in self.noticed or ev.cancelled_at:
            return
        if not self.ensure_access(who, f"look at {ev.title}"):
            return
        if self.over(ev):
            self.incident(who, "found out too late", f"only saw {ev.title} after it happened")
            return
        self.noticed[(who, ev.id)] = self.now
        lead = (ev.start - self.now).total_seconds() / 86400
        self.log(who, "noticed invitation", event=ev.title, how=how, days_ahead=round(lead, 1))
        self.read_event_page(who, ev)
        p = P[who]
        delay = timedelta(days=self.rng.expovariate(1 / p.respond_days))
        if who == "marcus" and self.rng.random() < 0.6:
            self.log(who, "didn't bother to RSVP", event=ev.title)
            return
        self.at(self.now + delay, self.respond, who, ev)
        if self.rng.random() < p.commenter * 0.5:
            self.at(self.now + delay + timedelta(hours=1), self.pre_comment, who, ev)

    def read_event_page(self, who: str, ev: Event):
        status, body = self.get(who, f"/events/{ev.id}")
        if status != 200:
            self.log(who, "couldn't open event page", status=status, event=ev.title)
            return body
        if ev.change and who not in ev.informed and not self.over(ev) and "event-banner-" in body:
            self.learn_change(who, ev, "the banner on the event page")
        # Only hosts get the guest list.
        if who not in ev.hosts:
            self.privacy_checks.append({"check": "non-host doesn't see the guest list",
                                        "passed": 'id="guest-list"' not in body})
        # Private comments must stay private.
        for q in self.questions:
            if q["event"] is ev and q["private"] and who != q["who"] and who not in ev.hosts:
                self.privacy_checks.append({
                    "check": "non-host can't read someone else's private comment",
                    "passed": q["text"][:30] not in body})
        return body

    # ---- answering ----------------------------------------------------------

    def decide(self, who: str, ev: Event) -> str:
        p = P[who]
        yes = 0.62
        if ev.kind in ("birthday", "surprise"):
            yes += 0.12
        if ev.honoree and P[ev.honoree].partner == who:
            yes = 0.97
        if who == "hannah" and ev.start.month >= 8 and ev.key != "seasonal-8":
            yes = 0.25
        if ev.start.month in (12,) and ev.kind != "seasonal":
            yes -= 0.1
        r = self.rng.random()
        if r < yes * (1 - p.flaky):
            return "yes"
        if r < yes * (1 - p.flaky) + 0.12 + p.flaky * 0.6:
            return "maybe"
        return "no"

    def respond(self, who: str, ev: Event, answer: str | None = None):
        if ev.cancelled_at and answer is None:
            return
        if not self.ensure_access(who, f"RSVP to {ev.title}"):
            # Try again once they're back in.
            self.at(self.now + timedelta(days=2), self.respond, who, ev, answer)
            return
        answer = answer or self.decide(who, ev)
        before = self.rsvp.get((who, ev.id))
        status, body = self.post(who, f"/events/{ev.id}/rsvp", {"response": answer, "from": "event"})
        if status == 409 and ev.cancelled_at:
            self.log(who, "RSVP refused: cancelled", event=ev.title)
            if who not in ev.informed:
                self.learn_change(who, ev, "the RSVP error page")
            return
        if status == 409:
            self.incident(who, "RSVP blocked (event over)", f"tried to RSVP to {ev.title} after it started")
            self.log(who, "RSVP refused: event over", event=ev.title)
            return
        ok = status == 200 and 'value="%s" required\n                checked' % answer in body or status == 200
        self.rsvp[(who, ev.id)] = answer
        self.rsvp_history.append({"who": who, "event": ev.id, "answer": answer, "before": before,
                                  "lead_days": (ev.start - self.now).total_seconds() / 86400})
        self.incident(who, "RSVPed" if before is None else "changed RSVP")
        self.log(who, "RSVPed" if before is None else "changed RSVP", event=ev.title,
                 answer=answer, before=before, status=status)
        if answer == "maybe":
            if self.rng.random() < 1 - P[who].flaky:
                when = ev.start - timedelta(days=self.rng.uniform(0.5, 3))
                self.at(max(when, self.now + timedelta(hours=2)), self.resolve_maybe, who, ev)
            else:
                self.incident(who, "left a maybe")
        if who == "ben" and P["lena"].key not in ev.invitees and "lena" not in ev.hosts and answer != "no" \
                and self.rng.random() < 0.8:
            self.comment(who, ev, "Is it ok if I bring Lena? 🙂", private=True, question=True)

    def resolve_maybe(self, who: str, ev: Event):
        if self.over(ev) or ev.cancelled_at:
            return
        late = self.rng.random() < 0.2
        if late:
            # Decides the day of, after the party has already started.
            self.at((ev.end or ev.start) + timedelta(minutes=10), self.respond, who, ev,
                    self.rng.choice(["yes", "no"]))
            return
        self.respond(who, ev, "yes" if self.rng.random() < 0.55 else "no")

    # ---- comments -------------------------------------------------------------

    QUESTIONS = [
        "What can I bring?", "Is there parking nearby?", "Are kids welcome?",
        "Should I bring a chair?", "Is it ok if I'm an hour late?", "Is there a dress code?",
    ]

    def pre_comment(self, who: str, ev: Event):
        if self.over(ev) or ev.cancelled_at:
            return
        if who == "sofia":
            self.comment(who, ev, "Heads up: I'm vegan, happy to bring my own main!", private=True, question=True)
        else:
            self.comment(who, ev, self.rng.choice(self.QUESTIONS), private=False, question=True)

    def comment(self, who: str, ev: Event, text: str, private: bool, question: bool = False):
        if not self.ensure_access(who, "comment"):
            return
        form = {"content": text}
        if private:
            form["private"] = "on"
        status, _ = self.post(who, f"/events/{ev.id}/comments", form)
        self.log(who, "commented", event=ev.title, private=private, text=text, status=status)
        self.incident(who, "commented")
        if question:
            self.questions.append({"who": who, "event": ev, "text": text, "private": private,
                                   "asked": self.now, "answered": None})

    def answer(self, q: dict, host: str, how: str):
        if q["answered"]:
            return
        q["answered"] = self.now
        ev = q["event"]
        if "Lena" in q["text"]:
            reply = "Of course, Lena's welcome!"
        elif "vegan" in q["text"]:
            reply = "Noted! There'll be a vegan option."
        else:
            reply = f"@{P[q['who']].name.split()[0]} " + self.rng.choice(
                ["Just yourself!", "Yes, street parking is easy.", "Totally fine.", "Sure!",
                 "Casual, come as you are."])
        self.comment(host, ev, reply, private=False)
        waited = (self.now - q["asked"]).total_seconds() / 3600
        self.waits["question answered"].append(waited)
        if waited > 72:
            self.incident(q["who"], "slow answer to a question",
                          f"waited {waited / 24:.0f} days for an answer to \"{q['text']}\" on {ev.title}")

    def host_checks(self, ev: Event, host: str, version: int | None = None):
        if ev.cancelled_at or self.over(ev) or (version is not None and version != ev.version):
            return
        if not self.ensure_access(host, "check headcount"):
            return
        status, body = self.get(host, f"/events/{ev.id}")
        m = re.search(r"<strong>(\d+)</strong> going", body)
        self.log(host, "checked the event page", event=ev.title, going=m and int(m.group(1)))
        for q in self.questions:
            if q["event"] is ev and not q["answered"]:
                self.answer(q, host, "page check")
        # Hosts see everyone invited and their answers on the page.
        section = re.search(r'<section id="guest-list".*?</section>', body, re.S)
        if not section:
            self.incident(host, "couldn't see who's coming", f"no guest list on the page for {ev.title}")
            return
        shown_names = html.unescape(section.group(0))
        listed = sum(1 for g in ev.invitees
                     if P[g].name in shown_names or (P[g].typed_name and P[g].typed_name in shown_names))
        assert listed == len(ev.invitees), f"guest list for {ev.title} shows {listed} of {len(ev.invitees)}"
        if (host, ev.id) not in self.guest_list_checked:
            self.guest_list_checked.add((host, ev.id))
            self.incident(host, "saw the guest list")
            # Menu planners download it for a spreadsheet.
            if P[host].host_detail >= 0.9 and len(ev.invitees) >= 8:
                status, csv_text = self.get(host, f"/events/{ev.id}/guests.csv")
                self.privacy_checks.append({"check": "host's CSV download has no emails or invite links",
                                            "passed": status == 200 and "@" not in csv_text and "/i/" not in csv_text})
                self.incident(host, "downloaded the guest list")
                self.log(host, "downloaded the guest list", event=ev.title, status=status)

    # ---- disruptions --------------------------------------------------------

    def cancel(self, ev: Event):
        host = ev.hosts[0]
        self.log(host, "had to cancel (sick): texted Maya", event=ev.title)
        self.incident(host, "had to cancel")
        self.at(self.now + self.admin_delay(urgent=True), self.admin_cancels, ev, self.now)
        if self.rng.random() < P[host].pinger:
            self.at(self.now + timedelta(hours=self.rng.uniform(0.5, 3)), self.host_tells, ev)

    def admin_cancels(self, ev: Event, asked: datetime):
        out = self.s.cli("event", "cancel", str(ev.id), "--note", "Sorry everyone, I've got the flu 🤒",
                         purpose=f"cancel {ev.title}")
        ev.cancelled_at, ev.change, ev.informed = self.now, "cancelled", set(ev.hosts)
        self.waits["cancel or move"].append((self.now - asked).total_seconds() / 3600)
        self.log(ADMIN, "cancelled the event", event=ev.title)
        self.after_change(ev, out)

    def rain_out(self, ev: Event):
        host = ev.hosts[0]
        self.log(host, "it's pouring: texted Maya to move the party a week", event=ev.title)
        self.incident(host, "had to reschedule")
        self.at(self.now + self.admin_delay(urgent=True), self.admin_moves, ev, self.now)
        if self.rng.random() < 0.9:
            self.at(self.now + timedelta(hours=self.rng.uniform(0.5, 2)), self.host_tells, ev)

    def admin_moves(self, ev: Event, asked: datetime):
        ev.original_start = ev.original_start or ev.start
        new_start = ev.start + timedelta(days=7)
        out = self.s.cli("event", "edit", str(ev.id), "--when", new_start.strftime("%Y-%m-%d %H:%M"),
                         "--note", "Rain! Same place, next Saturday.", purpose=f"move {ev.title}")
        assert "time was:" in out, out
        if self.now >= ev.original_start:
            self.incident(ADMIN, "moved a party after it should have started")
        duration = (ev.end - ev.start) if ev.end else None
        ev.start, ev.end = new_start, (new_start + duration if duration else None)
        ev.moved_at, ev.change, ev.informed = self.now, "moved", set(ev.hosts)
        ev.version += 1
        self.waits["cancel or move"].append((self.now - asked).total_seconds() / 3600)
        self.log(ADMIN, "moved the event", event=ev.title, to=new_start.isoformat(timespec="minutes"))
        # The original Saturday still comes, for anyone who didn't hear.
        self.at(ev.original_start + timedelta(minutes=30), self.old_date_passes, ev)
        self.at((ev.end or ev.start + timedelta(hours=4)) + timedelta(hours=1), self.party_happens, ev, ev.version)
        self.at(ev.start - timedelta(days=2), self.host_checks, ev, ev.hosts[0], ev.version)
        self.after_change(ev, out)

    def after_change(self, ev: Event, cli_out: str):
        """The CLI lists who said yes or maybe; Maya usually emails them."""
        self.incident(ADMIN, "cancelled or moved a party")
        m = re.search(r"said yes or maybe and may not check the site: (.+)", cli_out)
        names = [n.strip() for n in m.group(1).split(",")] if m else []
        to_tell = [k for k, p in P.items() if p.name in names]
        if to_tell and self.rng.random() < 0.8:
            self.at(self.now + timedelta(minutes=self.rng.randint(5, 60)), self.mail_merge, ev, to_tell, ev.change)
        elif to_tell:
            self.incident(ADMIN, "skipped the mail merge")

    def host_tells(self, ev: Event):
        """The host texts the people they remember to."""
        host = ev.hosts[0]
        self.log(host, f"texted some guests that it's {ev.change or 'changing'}", event=ev.title)
        for g in ev.invitees:
            if self.rng.random() < 0.6:
                self.at(self.now + timedelta(hours=self.rng.expovariate(1 / 3)), self.heard_by_text, g, ev)

    def heard_by_text(self, g: str, ev: Event):
        if ev.change and g not in ev.informed and not self.over(ev):
            self.learn_change(g, ev, "the host's text")

    def learn_change(self, who: str, ev: Event, how: str):
        ev.informed.add(who)
        ev.informed_how[who] = how
        self.incident(who, "heard about a change")
        self.log(who, f"found out the party was {ev.change}", event=ev.title, how=how)
        if ev.change == "moved" and self.rsvp.get((who, ev.id)) in ("yes", "maybe") and self.rng.random() < 0.35:
            # The new date doesn't work for everyone.
            self.at(self.now + timedelta(hours=self.rng.uniform(0.5, 24)), self.respond, who, ev,
                    self.rng.choice(["no", "maybe"]))

    def old_date_passes(self, ev: Event):
        for g in ev.invitees:
            if self.rsvp.get((g, ev.id)) == "yes" and g not in ev.informed and self.rng.random() < 0.8:
                self.incident(g, "showed up on the old date",
                              f"went to {ev.title} on {ev.original_start:%B %-d}, but it had moved a week")
                if self.calendar_was_stale(g, ev.moved_at):
                    self.incident(g, "calendar still had the old plan",
                                  f"my {P[g].calendar.title()} Calendar hadn't refreshed yet and still had {ev.title} on the old date")
                self.log(g, "showed up on the old date", event=ev.title)

    # ---- the party itself ------------------------------------------------------

    def party_happens(self, ev: Event, version: int):
        if version != ev.version or (ev.disruption == "rain" and not ev.moved_at):
            return  # It moved (or is about to); a later call covers the new date.
        if ev.cancelled_at:
            # Who didn't hear about the cancellation and showed up?
            for g in ev.invitees:
                if self.rsvp.get((g, ev.id)) == "yes" and g not in ev.informed and self.rng.random() < 0.85:
                    self.incident(g, "showed up to a cancelled party",
                                  f"drove to {ev.title} and nobody was there")
                    if self.calendar_was_stale(g, ev.cancelled_at):
                        self.incident(g, "calendar still had the old plan",
                                      f"my {P[g].calendar.title()} Calendar hadn't refreshed and still showed {ev.title} as on")
                    self.log(g, "showed up to a cancelled party", event=ev.title)
            return
        went = list(ev.hosts)
        surprise_seen = False
        for g in ev.invitees:
            ans = self.rsvp.get((g, ev.id))
            p = P[g]
            if (g, ev.id) not in self.noticed:
                if self.rng.random() < 0.15:
                    self.incident(g, "missed an invite entirely", f"never saw the {ev.title} invite")
                    self.incident(g, "found out too late", f"heard about {ev.title} afterwards")
                continue
            chance = {"yes": 1 - p.flaky * 0.5, "maybe": 0.45, "no": 0.03, None: 0.55 if g == "marcus" else 0.15}[ans]
            if self.rng.random() < chance:
                went.append(g)
                if ans != "yes":
                    self.incident(g, "came without a yes RSVP")
                    for h in ev.hosts:
                        self.incident(h, "unexpected guests")
            elif ans == "yes":
                self.incident(g, "no-show after yes")
        if ev.honoree and ev.honoree not in ev.hosts and ev.kind == "surprise":
            went.append(ev.honoree)
            surprise_seen = True
        self.attended[ev.id] = went
        self.log("everyone", "party happened", event=ev.title, invited=len(ev.invitees) + len(ev.hosts),
                 yes=sum(1 for g in ev.invitees if self.rsvp.get((g, ev.id)) == "yes") + len(ev.hosts),
                 attended=len(went), surprise=surprise_seen)
        for g in went:
            if g in ev.invitees and self.rng.random() < P[g].commenter * 0.6:
                self.at(self.now + timedelta(hours=self.rng.uniform(10, 60)), self.comment, g, ev,
                        self.rng.choice(["Thanks for hosting!! 🎉", "Such a fun night.",
                                         "Photos here: https://photos.example/album", "Best party of the year so far.",
                                         "Thank you! Still full."]), False)
        # Anyone who meant to answer but never did, trying the day after.
        for g in ev.invitees:
            if (g, ev.id) in self.noticed and (g, ev.id) not in self.rsvp and g != "marcus" and self.rng.random() < 0.3:
                self.at(self.now + timedelta(hours=self.rng.uniform(1, 12)), self.respond, g, ev, "yes")

    # ---- end of year checks ---------------------------------------------------

    def year_end(self):
        self.now = datetime(YEAR, 12, 30, 20, tzinfo=TZ)
        self.s.set_clock(self.now)
        # The surprise must not leak to its honoree, on any page.
        for ev in self.events:
            if ev.kind == "surprise":
                h = ev.honoree
                self.ensure_access(h, "privacy check")
                status, body = self.get(h, f"/events/{ev.id}")
                self.privacy_checks.append({"check": f"{P[h].name} gets 404 on their own surprise party page",
                                            "passed": status == 404})
                status, body = self.get(h, "/events/past")
                status2, body2 = self.get(h, "/events")
                self.privacy_checks.append({"check": f"surprise party absent from {P[h].name}'s event lists",
                                            "passed": ev.title not in body and ev.title not in body2})
                status, body = self.request(h, "GET", "/feed/" + self.feeds[h].rsplit("/", 1)[1])
                self.privacy_checks.append({"check": f"surprise party absent from {P[h].name}'s feed",
                                            "passed": ev.title not in body})
                status, body = self.request(h, "GET", "/calendar/" + self.feeds[h].rsplit("/", 1)[1] + ".ics")
                self.privacy_checks.append({"check": f"surprise party absent from {P[h].name}'s calendar",
                                            "passed": status == 200 and f"party-{ev.id}@" not in body
                                            and ev.title not in body})
        # Everyone looks back at their year (lazy-loaded past events).
        for k in self.ids:
            if self.ensure_access(k, "year in review"):
                status, body = self.get(k, "/events/past")
                n = body.count('class="event ')
                self.log(k, "loaded past events", status=status, events=n)
        out = self.s.cli("snapshot", "-o", str(self.s.workdir / "year-end.tar.xz"), purpose="year-end backup")
        self.snapshots.append((self.s.workdir / "year-end.tar.xz").stat().st_size)

    def monthly_snapshot(self):
        path = self.s.workdir / f"snap-{self.now:%m}.tar.xz"
        self.s.cli("snapshot", "-o", str(path), purpose="monthly backup")
        self.snapshots.append(path.stat().st_size)
        path.unlink()


def parse_feed(body: str) -> list[tuple[str, str, str]]:
    """(link, title, summary) for each Atom entry, as a feed reader sees them."""
    ns = {"a": "http://www.w3.org/2005/Atom"}
    root = ET.fromstring(body)
    out = []
    for e in root.findall("a:entry", ns):
        link = e.find("a:link", ns)
        out.append((link.get("href") if link is not None else "",
                    e.findtext("a:title", "", ns), e.findtext("a:summary", "", ns)))
    return out


def saturdayish(d: date, hour: int) -> datetime:
    """The Saturday on or after `d` (parties are on weekends)."""
    d = d + timedelta(days=(5 - d.weekday()) % 7)
    return datetime(d.year, d.month, d.day, hour, tzinfo=TZ)


def email_for(p: Persona) -> str:
    return p.name.split()[0].lower() + "@example.test"


# ---------------------------------------------------------------------------
# Metrics
# ---------------------------------------------------------------------------

def compute_metrics(sim: Sim) -> dict:
    real = [e for e in sim.events if e.id]
    held = [e for e in real if e.id in sim.attended]
    invites = sum(len(e.invitees) for e in real)
    noticed = sum(1 for e in real for g in e.invitees if (g, e.id) in sim.noticed)
    answered = sum(1 for e in real for g in e.invitees if (g, e.id) in sim.rsvp)
    answers = Counter(sim.rsvp[(g, e.id)] for e in real for g in e.invitees if (g, e.id) in sim.rsvp)
    yes_total = sum(1 for e in held for g in e.invitees if sim.rsvp.get((g, e.id)) == "yes") + sum(len(e.hosts) for e in held)
    att_total = sum(len(sim.attended[e.id]) for e in held)
    leads = [h["lead_days"] for h in sim.rsvp_history if h["before"] is None]
    by_route = defaultdict(list)
    for r in sim.http_log:
        by_route[r["route"]].append(r)
    cli = Counter(c["command"] for c in sim.s.cli_log)
    cli_purpose = Counter()
    tags = {
        ("guest", "import"): "import guests (setup and invitations)",
        ("guest", "export"): "mail-merge exports",
        ("guest", "list"): "resend lost links",
        ("guest", "allow-events"): "let friends create parties",
        ("rotate-link", ""): "rotate links",
        ("host", "add"): "add co-hosts to site-made parties",
        ("event", "add"): "create events",
        ("event", "edit"): "cancel or move events",
        ("event", "cancel"): "cancel or move events",
        ("snapshot", ""): "backups",
    }
    for c in sim.s.cli_log:
        sub = "" if c.get("sub", "").startswith("-") else c.get("sub", "")
        cli_purpose[tags.get((c["command"], sub), " ".join([c["command"], sub]).strip())] += 1
    def pct(xs, q):
        xs = sorted(xs)
        return xs[min(len(xs) - 1, int(q * len(xs)))] if xs else None
    totals = Counter()
    for who, c in sim.incidents.items():
        totals.update(c)
    return {
        "events_created": len(real),
        "events_held": len(held),
        "events_created_on_site": sum(1 for e in real if e.created_on_site),
        "plan_a_party_checks": {"run": len(sim.form_checks),
                                "failed": sorted({c["check"] for c in sim.form_checks if not c["passed"]})},
        "invitations_sent_by": {
            "hosts on the site": sum(len(e.invitees) for e in real if ADMIN not in e.hosts),
            "Maya's imports": sum(len(e.invitees) for e in real if ADMIN in e.hosts),
        },
        "newcomers_added_by_hosts": sorted(P[k].name for k in NEWCOMERS if k in sim.ids),
        "link_checks": {"run": len(sim.link_checks),
                        "failed": sorted({c["check"] for c in sim.link_checks if not c["passed"]}),
                        "kinds": sorted({c["check"] for c in sim.link_checks})},
        "can_create_events": sorted(P[k].name for k in sim.can_create),
        "events_cancelled": sum(1 for e in real if e.cancelled_at),
        "events_rescheduled": sum(1 for e in real if e.moved_at),
        "change_reach": {
            e.title: {"change": e.change,
                      "guests": len(e.invitees),
                      "heard_before_party": len(e.informed - set(e.hosts)),
                      "heard_from": dict(Counter(h for g, h in e.informed_how.items() if g not in e.hosts))}
            for e in real if e.change
        },
        "invitations": invites,
        "invitations_noticed_pct": round(100 * noticed / invites, 1),
        "invitations_answered_pct": round(100 * answered / invites, 1),
        "answers": dict(answers),
        "rsvp_changes": sum(1 for h in sim.rsvp_history if h["before"] is not None),
        "median_rsvp_lead_days": round(statistics.median(leads), 1) if leads else None,
        "yes_vs_attended": {"yes": yes_total, "attended": att_total},
        "waits_hours": {k: {"median": round(statistics.median(v), 1), "max": round(max(v), 1), "n": len(v)}
                        for k, v in sim.waits.items() if v},
        "cli_calls": sum(cli.values()),
        "cli_by_command": dict(Counter(" ".join([c["command"], "" if c.get("sub", "").startswith("-") else c.get("sub", "")]).strip()
                                       for c in sim.s.cli_log)),
        "cli_by_purpose": dict(cli_purpose.most_common()),
        "cli_chars_typed": sum(c["chars"] for c in sim.s.cli_log),
        "http": {route: {"n": len(rs), "p50_ms": round(pct([r["ms"] for r in rs], 0.5), 1),
                         "p95_ms": round(pct([r["ms"] for r in rs], 0.95), 1),
                         "statuses": dict(Counter(r["status"] for r in rs)),
                         "avg_kb": round(statistics.mean(r["bytes"] for r in rs) / 1024, 1)}
                 for route, rs in sorted(by_route.items())},
        "incident_totals": dict(totals.most_common()),
        "privacy_checks": {"run": len(sim.privacy_checks),
                           "failed": [c["check"] for c in sim.privacy_checks if not c["passed"]],
                           "kinds": sorted({c["check"] for c in sim.privacy_checks})},
        "calendar": {
            "subscribers": {k: P[k].calendar for k in sim.cal_url},
            "fetches": sum(1 for r in sim.http_log if r["route"] == "GET /calendar/{token}.ics"),
            "checks_run": len(sim.calendar_checks),
            "checks_failed": sorted({c["check"] for c in sim.calendar_checks if not c["passed"]}),
            "invites_noticed_via_calendar": sum(1 for d in sim.diary
                                                if d["action"] == "noticed invitation" and d.get("how") == "calendar app"),
        },
        "questions_asked": len(sim.questions),
        "questions_unanswered": sum(1 for q in sim.questions if not q["answered"]),
        "snapshot_kb": [round(s / 1024) for s in sim.snapshots],
    }


# ---------------------------------------------------------------------------
# The survey
# ---------------------------------------------------------------------------

SUS_ITEMS = [
    "I think that I would like to use this system frequently.",
    "I found the system unnecessarily complex.",
    "I thought the system was easy to use.",
    "I think that I would need the support of a technical person to be able to use this system.",
    "I found the various functions in this system were well integrated.",
    "I thought there was too much inconsistency in this system.",
    "I would imagine that most people would learn to use this system very quickly.",
    "I found the system very cumbersome to use.",
    "I felt very confident using the system.",
    "I needed to learn a lot of things before I could get going with this system.",
]

TASK_ITEMS = {
    "notice": "I found out about new invitations in time.",
    "rsvp": "Responding to an invitation was quick and easy.",
    "who": "I knew who else was coming.",
    "comments": "Comments were a good way to ask the host questions.",
    "trust": "I trust that only invited people can see our events.",
    "access": "I never had trouble getting into the site.",
    "host": "Hosting a party through the site was easy.",
    "changes": "When a party was cancelled or moved, I found out in time.",
}


def survey(sim: Sim, metrics: dict) -> list[dict]:
    rng = random.Random(4242)
    responses = []
    for p in PERSONAS:
        inc = sim.incidents[p.key]
        n_invited = sum(1 for e in sim.events if e.id and p.key in e.invitees)
        if n_invited == 0 and not inc["hosted"]:
            continue
        ex = lambda kind: (sim.examples.get((p.key, kind)) or [""])[0]
        sat = 0.76 + 0.04 * (p.tech - 3)
        pen = {
            "lost access": 0.14, "showed up to a cancelled party": 0.22, "missed an invite entirely": 0.08,
            "found out too late": 0.04, "RSVP blocked (event over)": 0.05, "waited on admin": 0.05,
            "couldn't see who's coming": 0.035, "showed up on the old date": 0.18,
            "short notice": 0.04, "reopened text link": 0.006,
            "unexpected guests": 0.01, "had to cancel": 0.06, "had to reschedule": 0.06,
            "slow answer to a question": 0.02,
        }
        for k, w in pen.items():
            sat -= w * min(inc[k], 3)
        sat += min(inc["RSVPed"], 10) * 0.006
        sat += min(inc["saw the guest list"], 3) * 0.02 + min(inc["heard about a change"], 2) * 0.01
        if p.notice == "feed":
            sat += 0.05
        if inc["subscribed to calendar"]:
            sat += 0.03
        sat += 0.03 * min(inc["created a party on the site"], 2) + 0.02 * min(inc["invited guests on the site"], 2)
        sat -= 0.12 * min(inc["locked out by the host"], 1) + 0.04 * min(inc["opened a newcomer's link first"], 1)
        sat += 0.03 if inc["claimed their link"] else 0
        sat -= 0.05 * min(inc["calendar still had the old plan"], 1)
        if p.key == "kenji":
            sat += 0.06  # values no accounts/no tracking a lot
        unanswered = sum(1 for q in sim.questions if q["who"] == p.key and not q["answered"])
        sat -= 0.03 * unanswered
        if p.key == ADMIN:
            sat = 0.84 - 0.0005 * max(0, metrics["cli_calls"] - 150) - min(0.08, 0.02 * inc["resent a link"]) \
                - min(0.06, 0.004 * inc["sent a mail merge"]) - 0.03 * inc["moved a party after it should have started"]
        sat = max(0.05, min(0.97, sat))
        sus = []
        for i in range(10):
            noise = rng.gauss(0, 0.45)
            if i in (3, 9):           # "need a technical person", "learn a lot"
                tilt = (3 - p.tech) * 0.35 + (0.6 if inc["lost access"] else 0)
                v = 5 - 4 * sat + tilt + noise if i % 2 else 1 + 4 * sat + noise
            elif i % 2 == 0:
                v = 1 + 4 * sat + noise
            else:
                v = 5 - 4 * sat + noise
            sus.append(int(min(5, max(1, round(v)))))
        sus_score = sum((v - 1) if i % 2 == 0 else (5 - v) for i, v in enumerate(sus)) * 2.5

        def lik(base: float) -> int:
            return int(min(5, max(1, round(base + rng.gauss(0, 0.4)))))

        tasks = {
            "notice": lik(4.6 - 1.2 * min(inc["missed an invite entirely"] + inc["found out too late"], 2)
                          - (0.6 if p.notice == "text" and not inc["subscribed to calendar"] else 0)
                          + (0.2 if inc["subscribed to calendar"] else 0) - 0.8 * min(inc["lost access"], 1)),
            "rsvp": lik(4.7 - 0.8 * min(inc["RSVP blocked (event over)"], 2) - (0.4 if p.tech <= 1 else 0)),
            # Hosts see names on their own parties; as guests everyone sees only counts.
            "who": lik(2.4 + (1.4 if inc["saw the guest list"] else 0)),
            "comments": lik(4.1 - 0.6 * unanswered
                            + (0.3 if p.notice == "feed" else 0)),
            "trust": lik(4.5 + (0.3 if p.key in ("kenji", "ines", "priya") else 0) - (0.5 if p.key == "sam" else 0)),
            "access": lik(4.8 - 1.8 * min(inc["lost access"] + inc["locked out by the host"], 1)
                          - (0.7 if inc["reopened text link"] else 0)),
        }
        if inc["hosted"] or p.key == ADMIN:
            tasks["host"] = lik(4.6 if p.key == ADMIN else 3.7 - 0.6 * min(inc["waited on admin"], 2)
                                + (0.4 if inc["saw the guest list"] else 0)
                                + (0.5 if inc["created a party on the site"] else 0)
                                + (0.4 if inc["invited guests on the site"] else 0)
                                - 0.4 * min(inc["had to cancel"] + inc["had to reschedule"], 1))
        tasks["changes"] = lik(4.3 - 1.5 * min(inc["showed up to a cancelled party"] + inc["showed up on the old date"], 1)
                               + (0.3 if inc["heard about a change"] else 0)) if (
            inc["heard about a change"] or inc["showed up to a cancelled party"] or inc["showed up on the old date"]
            or p.key == ADMIN) else None
        if tasks["changes"] is None:
            del tasks["changes"]
        nps = int(min(10, max(0, round(sat * 11 - 0.5 + rng.gauss(0, 0.8)))))

        liked, disliked, wish = feedback(p, inc, ex, sim, metrics, rng)
        responses.append({
            "who": p.key, "name": p.name, "role": "admin" if p.key == ADMIN else ("friend" if p.friend else "partner / plus-one"),
            "persona": p.note, "invited_to": n_invited, "hosted": inc["hosted"],
            "rsvps": inc["RSVPed"], "comments": inc["commented"],
            "sus": sus, "sus_score": sus_score, "tasks": tasks, "nps": nps,
            "liked": liked, "disliked": disliked, "wish": wish,
            "incidents": {k: v for k, v in inc.items()},
        })
    return responses


def feedback(p: Persona, inc: Counter, ex, sim: Sim, metrics: dict, rng: random.Random):
    simple = p.tech <= 2
    liked, disliked, wish = [], [], []
    if p.key == ADMIN:
        m = metrics
        imports = m["cli_by_command"].get("guest import", 0)
        liked += [
            "Once it's running it just works. I never restarted it all year, and the monthly snapshot is one command.",
            f"`guest import` is great: a host texts me names, I paste them into a CSV and the whole list is invited "
            f"in one command ({imports} imports all year).",
            "`event edit` and `event cancel` keep everyone's RSVPs, and the banner explains what happened. "
            "Moving the rain-out took one command.",
            "Hosts stopped asking me who's coming. They can see the list themselves now.",
        ]
        creators = [P[k].name.split()[0] for k in sim.can_create if k != ADMIN]
        if m["events_created_on_site"]:
            liked.append(f"Letting {', '.join(creators)} use the Plan a party form took "
                         f"{m['events_created_on_site']} parties off my plate.")
        made_for_others = m["waits_hours"].get("event creation", {})
        liked.append(f"Hosts invite their own guests now: {m['invitations_sent_by']['hosts on the site']} invitations "
                     f"this year that never went through me.")
        rotated = inc["rotated a link a host had claimed"]
        if rotated:
            disliked.append("A host opened a newcomer's link before sending it, which used it up. "
                            "I had to `rotate-link` and send the newcomer a new one myself.")
        if made_for_others:
            disliked.append(
                f"I still created {made_for_others['n']} parties for friends without the form "
                f"(median wait {made_for_others['median']}h, once {made_for_others['max'] / 24:.0f} days because I was traveling).")
        disliked += [
            f"The site doesn't send email, so I did {inc['sent a mail merge']} mail merges from `guest export` by hand: "
            "first-time links, plus every cancellation and move.",
        ]
        if inc["resent a link"]:
            disliked.append(f"I still re-sent lost links {inc['resent a link']} times.")
        if inc["moved a party after it should have started"]:
            disliked.append("I saw the rain-out text too late and moved the BBQ after people were already there.")
        wish.append("Have the site email new guests their link, and let hosts add co-hosts and edit their own parties.")
        return liked, disliked, wish

    # Likes, roughly in order of how often people mention them in real studies.
    if inc["RSVPed"]:
        liked.append("RSVPing is one tap, no app, no login." if simple else
                     "No account, no password, no app. Tap the link, pick yes/maybe/no, done.")
    if inc["subscribed to calendar"]:
        via_cal = [ev.title for ev in sim.events if ev.informed_how.get(p.key) == "calendar app"]
        liked.append(f"Every party just shows up in my {p.calendar.title()} calendar" + (
            f", and when {via_cal[0]} changed, my calendar changed with it." if via_cal else
            ". I don't have to remember to check the site."))
    if p.notice == "feed" and inc["subscribed to feed"]:
        liked.append("The Atom feed in my reader means I see new invites and comments the same morning.")
    if p.key in ("kenji", "ines", "priya") or (inc["commented"] and rng.random() < 0.3):
        liked.append("It's private. Only the people invited can see the party, and no ads or tracking like Evite.")
    if p.key in ("ines", "priya") and sim.privacy_checks:
        liked.append("We pulled off Theo's surprise party on it and he never saw a thing.")
    if p.key == "sofia" or inc["commented"] >= 3:
        liked.append("Private comments are great for telling the host about food stuff without announcing it to everyone."
                     if p.key == "sofia" else "Comments on the event page keep the questions out of the group chat.")
    if inc["saw the guest list"]:
        liked.append("As a host I can see exactly who's coming, and I downloaded the list to plan food."
                     if inc["downloaded the guest list"] else
                     "As a host I can see who said yes, maybe or nothing right on the page.")
    if inc["created a party on the site"]:
        n = inc["created a party on the site"]
        liked.append(f"I put {'my party' if n == 1 else f'{n} parties'} up myself with the Plan a party form"
                     + (", and it caught when I typed the end time wrong." if inc["form caught a mistake"] else
                        " instead of waiting on Maya."))
    if inc["invited guests on the site"]:
        liked.append("I invite people myself from the party page with their emails. For someone new, it gives me "
                     "their link to send.")
    if inc["claimed their link"]:
        host = next((P[h].name.split()[0] for ev in sim.events for h in ev.hosts if p.key in ev.invitees), "my friend")
        liked.append(f"The link {host} sent me became my own private link when I opened it"
                     + (", and I could fix the nickname they'd typed for me." if inc["fixed their name"] else "."))
    if inc["made themselves a new link"]:
        liked.append("When I lost my phone I made myself a new link in seconds, and the old one stopped working.")
    if inc["heard about a change"] and not (inc["showed up to a cancelled party"] or inc["showed up on the old date"]):
        liked.append("When a party moved or got cancelled there was a big banner explaining it, and my RSVP stayed put.")
    if p.key == "kenji":
        liked.append("Dark mode toggle, pages load instantly, and it works fine without JavaScript.")
    if p.key == "rosa":
        liked.append("Big simple buttons. I just open the text from Maya and it shows me the party.")
    if not p.friend:
        liked.append("I didn't have to sign up for anything to come to a friend-of-a-friend's party.")
    if not liked:
        liked.append("It's simple and it does the basic thing.")

    # Dislikes, from what actually happened to them.
    if inc["lost access"]:
        disliked.append(
            f"After my new {sim.devices[p.key].label} the site just said 'not found' with a trombone. I thought the party "
            "was cancelled. I had to text Maya for my link again." if simple or p.key == "dev" else
            f"When I switched devices it {ex('lost access')}. I had to ask Maya for my link.")
    if inc["reopened text link"] and p.key == "rosa":
        disliked.append(f"I have to find Maya's old text every time I want to look ({inc['reopened text link']} times this year). "
                        "If I delete that text I'm locked out.")
    if inc["showed up to a cancelled party"]:
        disliked.append(f"I {ex('showed up to a cancelled party')}. Apparently there was a banner on the site, "
                        "but I didn't look and nobody told me.")
    if inc["showed up on the old date"]:
        disliked.append(f"I {ex('showed up on the old date')}. The site knew; it just didn't tell me.")
    if inc["calendar still had the old plan"]:
        disliked.append(f"I trusted the calendar subscription, but {ex('calendar still had the old plan')}.")
    if inc["missed an invite entirely"] or inc["found out too late"]:
        what = ex("missed an invite entirely") or ex("found out too late")
        disliked.append(f"I {what}. Nothing tells me when I'm invited unless someone texts me." if p.notice != "feed" else
                        f"I {what}.")
    if inc["RSVP blocked (event over)"]:
        disliked.append(f"I {ex('RSVP blocked (event over)')} and got an error. I just wanted to say I was coming late.")
    if inc["opened a newcomer's link first"]:
        tested = "opened a newcomer's link first"
        disliked.append(f"I {ex(tested)}. The warning was on the page; I didn't read it.")
    if inc["locked out by the host"]:
        disliked.append(f"The link my host sent me just said 'not found'. They'd opened it themselves first. "
                        "Maya had to send me a new one.")
    if inc["made themselves a new link"] and inc["resubscribed after a new link"]:
        disliked.append("Making a new link also changed my calendar and feed addresses, so I had to subscribe again.")
    if inc["waited on admin"]:
        disliked.append(f"I can't post my own party. I {ex('waited on admin')}.")
    elif inc["asked admin to create event"] and not inc["waited on admin"]:
        disliked.append("Having to ask Maya to put my party up feels weird, even though she was quick.")
    if inc["slow answer to a question"]:
        disliked.append(f"I {ex('slow answer to a question')}. Hosts don't get told when someone comments.")
    if inc["unexpected guests"]:
        disliked.append("People who never RSVPed showed up anyway, so my headcount was off.")
    if p.key == "ben":
        disliked.append("There's no plus-one. I had to ask privately every time if Lena could come.")
    if not p.friend:
        disliked.append("I didn't know most of the names on the page, and I couldn't see who was coming, just numbers.")
    if not disliked:
        disliked.append("Nothing major. Maybe reminders the day before." if rng.random() < 0.6 else
                        "It's a bit plain looking.")

    # One wish each, keyed to their biggest pain.
    if inc["showed up to a cancelled party"] or inc["showed up on the old date"]:
        wish.append("An email or text when a party is cancelled or moved, not just a banner.")
    elif inc["lost access"] or p.key == "rosa":
        wish.append("A way to get back in by myself, like emailing me my link.")
    elif inc["locked out by the host"] or inc["opened a newcomer's link first"]:
        wish.append("Have the site email new people their link, so the host never has to handle it.")
    elif inc["created a party on the site"] and len([e for e in sim.events if e.hosts[0] == p.key and len(e.hosts) > 1]):
        wish.append("Let me add a co-host myself.")
    elif inc["waited on admin"] or inc["asked admin to create event"]:
        wish.append("Let hosts create and edit their own parties without going through Maya.")
    elif inc["missed an invite entirely"] or inc["found out too late"] or p.notice == "text":
        wish.append("Notifications (email or text) when I'm invited and a reminder the day before.")
    elif p.key == "ben":
        wish.append("A plus-one option on the RSVP.")
    elif not p.friend:
        wish.append("Show who else is going (names, not just numbers).")
    else:
        wish.append(rng.choice(["Show who else is going.", "Reminders the day before.",
                                "A plus-one option on the RSVP."]))
    return liked, disliked, wish


# ---------------------------------------------------------------------------
# Report
# ---------------------------------------------------------------------------

def write_report(out: Path, sim: Sim, metrics: dict, responses: list[dict]):
    lines = [f"# party-time usability study: simulated {YEAR}", ""]
    m = metrics
    lines += [
        f"- {len([p for p in PERSONAS if p.friend])} friends (1 admin) + {len(OUTSIDERS)} partners/plus-ones",
        f"- {m['events_created']} events created, {m['events_held']} held, {m['events_cancelled']} cancelled, "
        f"{m['events_rescheduled']} rained out and recreated",
        f"- {m['invitations']} invitations; {m['invitations_noticed_pct']}% noticed before the party, "
        f"{m['invitations_answered_pct']}% answered",
        f"- Answers: {m['answers']}; {m['rsvp_changes']} changed later; median RSVP {m['median_rsvp_lead_days']} days ahead",
        f"- Said yes: {m['yes_vs_attended']['yes']}, actually came: {m['yes_vs_attended']['attended']}",
        f"- Admin CLI: {m['cli_calls']} commands, {m['cli_chars_typed']:,} characters typed: {m['cli_by_purpose']}",
        f"- Waits (hours): {m['waits_hours']}",
        f"- Privacy checks: {m['privacy_checks']['run']} run, failed: {m['privacy_checks']['failed'] or 'none'}",
        "", "## Survey", "",
        "| Participant | Role | SUS | NPS | " + " | ".join(TASK_ITEMS) + " |",
        "|---|---|---|---|" + "---|" * len(TASK_ITEMS),
    ]
    for r in responses:
        lines.append(f"| {r['name']} | {r['role']} | {r['sus_score']:.1f} | {r['nps']} | " +
                     " | ".join(str(r["tasks"].get(k, "")) for k in TASK_ITEMS) + " |")
    lines += ["", "Task statements (1 = strongly disagree, 5 = strongly agree):", ""]
    lines += [f"- **{k}**: {v}" for k, v in TASK_ITEMS.items()]
    lines += [""]
    for r in responses:
        lines += [f"### {r['name']} ({r['role']}, SUS {r['sus_score']:.1f}, NPS {r['nps']})", "",
                  f"*{r['persona']}* Invited to {r['invited_to']}, hosted {r['hosted']}, "
                  f"{r['rsvps']} RSVPs, {r['comments']} comments.", "", "**Liked**", ""]
        lines += [f"- {x}" for x in r["liked"]]
        lines += ["", "**Didn't like**", ""] + [f"- {x}" for x in r["disliked"]]
        lines += ["", "**Wish**", ""] + [f"- {x}" for x in r["wish"]] + [""]
    (out / "report.md").write_text("\n".join(lines))


# ---------------------------------------------------------------------------

def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--seed", type=int, default=2027)
    ap.add_argument("--out", type=Path, default=REPO / "study" / "out")
    ap.add_argument("--bin", type=Path, help="a party-time built with --features sim-clock "
                    "(default: build one into target/sim)")
    args = ap.parse_args()

    binary = args.bin
    if binary is None:
        print("==> Building party-time with the sim-clock feature (target/sim)", file=sys.stderr)
        subprocess.run(["cargo", "build", "--features", "sim-clock", "--target-dir", "target/sim"],
                       cwd=REPO, check=True)
        binary = REPO / "target" / "sim" / "debug" / "party-time"

    out = args.out.resolve()
    # Two runs sharing an output folder would wipe each other's database and
    # admin token mid-year ("missing or wrong admin token"), so take a lock.
    out.parent.mkdir(parents=True, exist_ok=True)
    lock = open(out.parent / f".{out.name}.lock", "w")
    try:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError:
        raise SystemExit(f"another simulation is already writing to {out}; wait for it to finish, "
                         f"or pass a different --out")
    if out.exists():
        shutil.rmtree(out)
    out.mkdir(parents=True)
    server = Server(binary.resolve(), out)
    sim = Sim(server, args.seed)
    t0 = time.time()
    try:
        print("==> Setting up the group", file=sys.stderr)
        sim.setup_people()
        sim.plan_year()
        for m in range(1, 13):
            sim.at(datetime(YEAR, m, 28, 23, tzinfo=TZ), sim.monthly_snapshot)
        print(f"==> Simulating {YEAR}", file=sys.stderr)
        sim.run()
        sim.year_end()
    finally:
        server.stop()
    metrics = compute_metrics(sim)
    responses = survey(sim, metrics)
    metrics["sus_mean"] = round(statistics.mean(r["sus_score"] for r in responses), 1)
    metrics["nps"] = round(100 * (sum(r["nps"] >= 9 for r in responses) - sum(r["nps"] <= 6 for r in responses))
                           / len(responses))
    metrics["sim_seconds"] = round(time.time() - t0, 1)
    with open(out / "diary.jsonl", "w") as f:
        for d in sim.diary:
            f.write(json.dumps(d, ensure_ascii=False) + "\n")
    (out / "metrics.json").write_text(json.dumps(metrics, indent=2, ensure_ascii=False))
    (out / "survey.json").write_text(json.dumps(responses, indent=2, ensure_ascii=False))
    (out / "cli_log.json").write_text(json.dumps(server.cli_log, indent=2, ensure_ascii=False))
    write_report(out, sim, metrics, responses)
    print(f"==> Done in {metrics['sim_seconds']}s: {len(sim.diary)} diary entries, "
          f"{len(sim.http_log)} HTTP requests, {metrics['cli_calls']} CLI commands", file=sys.stderr)
    print(f"    SUS mean {metrics['sus_mean']}, NPS {metrics['nps']}; see {out / 'report.md'}", file=sys.stderr)


if __name__ == "__main__":
    main()
