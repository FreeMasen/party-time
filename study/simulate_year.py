#!/usr/bin/env python3
"""Usability study: a simulated year of parties for one friend group.

Drives a real party-time server (built with the `sim-clock` feature) through
2027 the way a group of friends would use it, then has every participant
fill in a survey grounded in what actually happened to them.

* Maya is the group's admin: she runs the CLI. Everyone else hosts too, but
  has to ask Maya to create their events, invite people, and look up who's
  coming.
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
import heapq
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
]
P = {p.key: p for p in PERSONAS}
FRIENDS = [p.key for p in PERSONAS if p.friend]
OUTSIDERS = [p.key for p in PERSONAS if not p.friend]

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
        self.proc = subprocess.Popen(cmd, cwd=REPO, env=self.env,
                                     stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
        for _ in range(100):
            try:
                urllib.request.urlopen(self.base + "/css/style.css", timeout=1)
                if self.token_file.exists():
                    break
            except Exception:
                time.sleep(0.1)
        else:
            raise SystemExit("server didn't start: " + (self.proc.stderr.read().decode() if self.proc.stderr else ""))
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
        self.cli_log.append({"command": args[0], "purpose": purpose, "typed": typed,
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
    kind: str                      # birthday | seasonal | surprise | rain-date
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
    replaced_by: "Event | None" = None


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
        self.asked_for_list: set[tuple[str, int]] = set()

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
        while self.queue:
            when, _, fn, args = heapq.heappop(self.queue)
            if when > self.now:
                self.now = when
            self.s.set_clock(self.now)
            fn(*args)

    # ---- HTTP --------------------------------------------------------------

    def get(self, who: str, path: str) -> tuple[int, str]:
        return self.request(who, "GET", path)

    def post(self, who: str, path: str, form: dict) -> tuple[int, str]:
        return self.request(who, "POST", path, urllib.parse.urlencode(form).encode())

    def request(self, who: str, method: str, path: str, data: bytes | None = None):
        dev = self.devices[who]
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
        route = re.sub(r"/\d+", "/{id}", re.sub(r"/(i|feed)/[0-9a-f]+", r"/\1/{token}", path))
        self.http_log.append({"route": f"{method} {route}", "status": status, "ms": ms,
                              "bytes": len(body)})
        return status, body

    # ---- access: getting a working cookie ---------------------------------

    def open_link(self, who: str, why: str) -> bool:
        status, body = self.get(who, "/i/" + self.links[who].rsplit("/", 1)[1])
        self.has_opened_link.add(who)
        self.log(who, "opened invite link", why=why, status=status)
        return status == 200

    def ensure_access(self, who: str, purpose: str) -> bool:
        """Gets `who` onto /events. Returns False if they're stuck for now."""
        p = P[who]
        if who in self.locked_out:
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

    def admin_delay(self) -> timedelta:
        busy = self.now.month in (4, 11, 12)
        r = self.rng.random()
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
        for p in PERSONAS:
            if p.key == ADMIN:
                continue
            out = self.s.cli("guest", "add", "--name", p.name, "--email", email_for(p),
                             purpose=f"add {p.name}")
            self.ids[p.key] = int(re.search(r"Created guest (\d+)", out).group(1))
            self.links[p.key] = re.search(r"Their link: (\S+)", out).group(1)
        for g in (x["guest"] for x in self.s.admin_json("/guests")):
            for k, gid in self.ids.items():
                if g["guest_id"] == gid:
                    self.feeds[k] = g["feed"]
        self.open_link(ADMIN, "admin's own link")
        for k, p in P.items():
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
        else:
            self.log(host, "texted Maya to set up their party", event=ev.title,
                     guests=len(ev.invitees))
            self.incident(host, "asked admin to create event")
            self.at(self.now + self.admin_delay(), self.create, ev)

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
        for g in ev.invitees:
            self.s.cli("invite", "--event", str(ev.id), "--guest", str(self.ids[g]),
                       purpose=f"invite {P[g].name} to {ev.title}")
        self.log(ADMIN, "created event and sent invites", event=ev.title, id=ev.id,
                 cli_calls=1 + len(ev.invitees))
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
        # First-timers need their link texted by Maya.
        for g in ev.invitees:
            if g not in self.has_opened_link and g != ADMIN:
                self.incident(ADMIN, "texted a first-time link")
                self.at(self.now + timedelta(minutes=self.rng.randint(10, 300)),
                        self.first_link, g, ev)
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
        self.at((ev.end or ev.start + timedelta(hours=4)) + timedelta(hours=1), self.party_happens, ev)
        if ev.disruption == "cancel":
            self.at(ev.start - timedelta(hours=self.rng.uniform(18, 30)), self.cancel, ev)
        if ev.disruption == "rain":
            self.at(ev.start - timedelta(hours=5), self.rain_out, ev)

    def first_link(self, who: str, ev: Event):
        self.log(ADMIN, "texted first-time invite link", to=who, event=ev.title)
        self.at(self.now + timedelta(hours=self.rng.expovariate(1 / 6)), self.notice, who, ev,
                "Maya's text with their link")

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
                if who in ev.invitees and (who, ev.id) not in self.noticed and not self.over(ev):
                    self.notice(who, ev, "feed reader")
                if ev.cancelled_at and self.rsvp.get((who, ev.id)) == "yes" and not self.over(ev):
                    # The host's CANCELLED comment shows up in the reader.
                    self.read_event_page(who, ev)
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
                    if (who, ev.id) not in self.noticed and not self.over(ev):
                        self.notice(who, ev, "weekly check of the site")
                    if ev.cancelled_at and self.rsvp.get((who, ev.id)) == "yes" and not self.over(ev):
                        self.read_event_page(who, ev)
        nxt = self.now + timedelta(days=7)
        if nxt.year <= YEAR:
            self.at(nxt.replace(minute=self.rng.randint(0, 59)), self.weekly_check, who)

    def notice(self, who: str, ev: Event, how: str):
        if (who, ev.id) in self.noticed or ev.cancelled_at and how != "caught up":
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
        if ev.cancelled_at and "CANCELLED" in body and self.rsvp.get((who, ev.id)) != "no":
            self.log(who, "saw the cancellation comment", event=ev.title)
            self.post(who, f"/events/{ev.id}/rsvp", {"response": "no", "from": "event"})
            self.rsvp[(who, ev.id)] = "no"
            self.incident(who, "informed of cancellation")
        if ev.replaced_by and (who, ev.replaced_by.id) not in self.noticed and "moved" in body:
            self.notice(who, ev.replaced_by, "rain-out comment on the old event")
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

    def host_checks(self, ev: Event, host: str):
        if ev.cancelled_at or self.over(ev):
            return
        if not self.ensure_access(host, "check headcount"):
            return
        status, body = self.get(host, f"/events/{ev.id}")
        m = re.search(r"<strong>(\d+)</strong> going", body)
        self.log(host, "checked the event page", event=ev.title, going=m and int(m.group(1)))
        for q in self.questions:
            if q["event"] is ev and not q["answered"]:
                self.answer(q, host, "page check")
        # The host wants names, which only the admin CLI shows.
        if host == ADMIN:
            self.s.cli("rsvps", "--event", str(ev.id), purpose=f"headcount for {ev.title}")
        elif (host, ev.id) not in self.asked_for_list and self.rng.random() < P[host].host_detail:
            self.asked_for_list.add((host, ev.id))
            self.incident(host, "couldn't see who's coming",
                          f"the page for {ev.title} only showed counts, not names")
            self.log(host, "texted Maya: 'who's actually coming?'", event=ev.title)
            asked = self.now
            delay = self.admin_delay()
            if self.now + delay < ev.start:
                self.at(self.now + delay, self.admin_headcount, ev, host, asked)
            else:
                self.incident(host, "never got the guest list", f"no names before {ev.title}")

    def admin_headcount(self, ev: Event, host: str, asked: datetime):
        out = self.s.cli("rsvps", "--event", str(ev.id), purpose=f"guest list for {P[host].name}")
        self.incident(ADMIN, "looked up a guest list for a host")
        self.waits["guest list"].append((self.now - asked).total_seconds() / 3600)
        self.log(ADMIN, "texted the guest list", to=host, event=ev.title, lines=out.count("\n"))

    # ---- disruptions --------------------------------------------------------

    def cancel(self, ev: Event):
        host = ev.hosts[0]
        ev.cancelled_at = self.now
        self.log(host, "had to cancel (sick)", event=ev.title)
        self.incident(host, "had to cancel")
        # There's no cancel button: the host posts a comment and asks Maya.
        if self.ensure_access(host, "cancel"):
            self.comment(host, ev, "CANCELLED, sorry everyone, I've got the flu 🤒", private=False)
        if self.rng.random() < P[host].pinger:
            self.log(host, "texted some guests about the cancellation", event=ev.title)
            for g in ev.invitees:
                if self.rng.random() < 0.6:
                    self.at(self.now + timedelta(hours=self.rng.uniform(0.5, 6)), self.read_event_page, g, ev)
        self.incident(ADMIN, "asked to cancel an event (no command for it)")

    def rain_out(self, ev: Event):
        host = ev.hosts[0]
        self.log(host, "it's pouring: moving the party a week", event=ev.title)
        new = Event(ev.key + "-raindate", ev.title + " (rain date)", "rain-date", ev.hosts,
                    list(ev.invitees), ev.start + timedelta(days=7), ev.end + timedelta(days=7),
                    ev.location, ev.description + "\n\n*Moved from last week because of rain.*")
        ev.replaced_by = new
        ev.cancelled_at = self.now
        self.events.append(new)
        self.incident(ADMIN, "recreated an event to change its date (no edit command)")
        self.incident(host, "had to reschedule")
        new.requested_at = self.now
        self.at(self.now + timedelta(minutes=self.rng.randint(20, 120)), self.create, new)
        self.comment(host, ev, "Rain! We moved to next Saturday: CANCELLED for today, see the new invite (moved).",
                     private=False)
        if self.rng.random() < 0.9:
            self.at(self.now + timedelta(hours=1), self.host_ping, ev, "rain-out")

    # ---- the party itself ------------------------------------------------------

    def party_happens(self, ev: Event):
        if ev.cancelled_at and not ev.replaced_by:
            # Who didn't hear about the cancellation and showed up?
            for g in ev.invitees:
                if self.rsvp.get((g, ev.id)) == "yes" and self.rng.random() < 0.85:
                    self.incident(g, "showed up to a cancelled party",
                                  f"drove to {ev.title} and nobody was there")
                    self.log(g, "showed up to a cancelled party", event=ev.title)
            return
        if ev.replaced_by:
            for g in ev.invitees:
                if (g, ev.replaced_by.id) not in self.noticed and self.rsvp.get((g, ev.id)) == "yes":
                    self.incident(g, "confused by the rain date",
                                  f"had RSVPed yes to the original {ev.title} and missed the move")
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
        # Everyone looks back at their year (lazy-loaded past events).
        for k in P:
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
    for c in sim.s.cli_log:
        tag = ("set up guests" if c["command"] == "guest" and c["purpose"].startswith("add") else
               "create events" if c["command"] == "event" else
               "invite guests" if c["command"] == "invite" else
               "guest lists for hosts" if c["command"] == "rsvps" else
               "resend lost links" if c["command"] == "guest" else
               "backups" if c["command"] == "snapshot" else c["command"])
        cli_purpose[tag] += 1
    def pct(xs, q):
        xs = sorted(xs)
        return xs[min(len(xs) - 1, int(q * len(xs)))] if xs else None
    totals = Counter()
    for who, c in sim.incidents.items():
        totals.update(c)
    return {
        "events_created": len(real),
        "events_held": len(held),
        "events_cancelled": sum(1 for e in real if e.cancelled_at and not e.replaced_by),
        "events_rescheduled": sum(1 for e in real if e.replaced_by),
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
        "cli_by_command": dict(cli),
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
            "couldn't see who's coming": 0.035, "never got the guest list": 0.06,
            "confused by the rain date": 0.1, "short notice": 0.04, "reopened text link": 0.006,
            "unexpected guests": 0.01, "had to cancel": 0.06, "had to reschedule": 0.06,
            "slow answer to a question": 0.02,
        }
        for k, w in pen.items():
            sat -= w * min(inc[k], 3)
        sat += min(inc["RSVPed"], 10) * 0.006
        if p.notice == "feed":
            sat += 0.05
        if p.key == "kenji":
            sat += 0.06  # values no accounts/no tracking a lot
        unanswered = sum(1 for q in sim.questions if q["who"] == p.key and not q["answered"])
        sat -= 0.03 * unanswered
        if p.key == ADMIN:
            sat = 0.84 - 0.0005 * max(0, metrics["cli_calls"] - 150) - min(0.08, 0.02 * inc["resent a link"]) \
                - min(0.1, 0.005 * inc["looked up a guest list for a host"])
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
                          - (0.6 if p.notice == "text" else 0) - 0.8 * min(inc["lost access"], 1)),
            "rsvp": lik(4.7 - 0.8 * min(inc["RSVP blocked (event over)"], 2) - (0.4 if p.tech <= 1 else 0)),
            "who": lik(2.6 - 0.7 * min(inc["couldn't see who's coming"], 2) + (1.5 if p.key == ADMIN else 0)),
            "comments": lik(4.1 - 0.6 * unanswered - (0.8 if inc["showed up to a cancelled party"] else 0)
                            + (0.3 if p.notice == "feed" else 0)),
            "trust": lik(4.5 + (0.3 if p.key in ("kenji", "ines", "priya") else 0) - (0.5 if p.key == "sam" else 0)),
            "access": lik(4.8 - 1.8 * min(inc["lost access"], 1) - (0.7 if inc["reopened text link"] else 0)),
        }
        if inc["hosted"] or p.key == ADMIN:
            tasks["host"] = lik(4.6 if p.key == ADMIN else 3.6 - 0.6 * min(inc["waited on admin"], 2)
                                - 0.4 * min(inc["couldn't see who's coming"], 2) - 0.6 * min(inc["had to cancel"] + inc["had to reschedule"], 1))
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
        liked += [
            "Once it's running it just works. I never restarted it all year, and the monthly snapshot is one command.",
            "Nobody needed an account or a password. I add a person, text them a link, done.",
            f"The CLI is fast and predictable. `event add` with a few `--host` flags is nice.",
        ]
        disliked += [
            f"I was the bottleneck for everything. I ran {m['cli_calls']} commands this year, "
            f"{m['cli_by_purpose'].get('invite guests', 0)} of them were `invite`, one guest at a time.",
            f"Friends texted me to create their parties (median wait {m['waits_hours'].get('event creation', {}).get('median', '?')}h, "
            f"once {m['waits_hours'].get('event creation', {}).get('max', 0) / 24:.0f} days because I was traveling).",
            "There's no way to edit or cancel an event. For the Fourth of July rain-out I had to make a whole new "
            "event and re-invite everyone, and Marcus's cancelled birthday is still sitting there looking like it happened.",
            f"I looked up guest lists for hosts {inc['looked up a guest list for a host']} times"
            + (f" and re-sent lost links {inc['resent a link']} times" if inc["resent a link"] else "")
            + ". That's support work, not party planning.",
        ]
        wish.append("Let hosts create and manage their own events, and invite a whole group in one command.")
        return liked, disliked, wish

    # Likes, roughly in order of how often people mention them in real studies.
    if inc["RSVPed"]:
        liked.append("RSVPing is one tap, no app, no login." if simple else
                     "No account, no password, no app. Tap the link, pick yes/maybe/no, done.")
    if p.notice == "feed" and inc["subscribed to feed"]:
        liked.append("The Atom feed in my reader means I see new invites and comments the same morning.")
    if p.key in ("kenji", "ines", "priya") or (inc["commented"] and rng.random() < 0.3):
        liked.append("It's private. Only the people invited can see the party, and no ads or tracking like Evite.")
    if p.key in ("ines", "priya") and sim.privacy_checks:
        liked.append("We pulled off Theo's surprise party on it and he never saw a thing.")
    if p.key == "sofia" or inc["commented"] >= 3:
        liked.append("Private comments are great for telling the host about food stuff without announcing it to everyone."
                     if p.key == "sofia" else "Comments on the event page keep the questions out of the group chat.")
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
        disliked.append(f"I {ex('showed up to a cancelled party')}. The only notice was a comment on the page. "
                        "Nothing told me it was cancelled.")
    if inc["confused by the rain date"]:
        disliked.append(f"The rain date was a separate event and my old yes just sat there. I {ex('confused by the rain date').split(' and ')[-1]}.")
    if inc["missed an invite entirely"] or inc["found out too late"]:
        what = ex("missed an invite entirely") or ex("found out too late")
        disliked.append(f"I {what}. Nothing tells me when I'm invited unless someone texts me." if p.notice != "feed" else
                        f"I {what}.")
    if inc["RSVP blocked (event over)"]:
        disliked.append(f"I {ex('RSVP blocked (event over)')} and got an error. I just wanted to say I was coming late.")
    if inc["couldn't see who's coming"]:
        nolist = "couldn't see who's coming"
        first = ex(nolist)
        disliked.append(f"As a host I couldn't see who said yes. {first[:1].upper() + first[1:]}, "
                        f"so I had to text Maya for the list ({inc[nolist]} times).")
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
    if p.key in ("hannah", "theo", "priya") and rng.random() < 0.7:
        disliked.append("No way to add the party to my calendar. I copy the date by hand.")
    if not p.friend:
        disliked.append("I didn't know most of the names on the page, and I couldn't see who was coming, just numbers.")
    if not disliked:
        disliked.append("Nothing major. Maybe reminders the day before." if rng.random() < 0.6 else
                        "It's a bit plain looking.")

    # One wish each, keyed to their biggest pain.
    if inc["showed up to a cancelled party"] or inc["confused by the rain date"]:
        wish.append("Real cancel/reschedule that tells everyone (email or text).")
    elif inc["lost access"] or p.key == "rosa":
        wish.append("A way to get back in by myself, like emailing me my link.")
    elif inc["couldn't see who's coming"] or inc["waited on admin"]:
        wish.append("Let hosts create events and see the guest list with names.")
    elif inc["missed an invite entirely"] or inc["found out too late"] or p.notice == "text":
        wish.append("Notifications (email or text) when I'm invited and a reminder the day before.")
    elif p.key == "ben":
        wish.append("A plus-one option on the RSVP.")
    elif not p.friend:
        wish.append("Show who else is going (names, not just numbers).")
    else:
        wish.append(rng.choice(["Add to calendar (.ics) link.", "Show who else is going.",
                                "Reminders the day before."]))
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

    out = args.out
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
