# party-time

An invite-only site for a group's parties: who's invited, who's coming, who's
bringing what, and the talk about each party, in one place.

## What it does

**Getting in**
- Everyone has a private link (`/i/…`). Opening it signs that browser in;
  after that, go straight to `/events`.
- Signed out? The front page offers, as the site allows: a passkey, an email
  and password, an emailed sign-in link, or your private link again.
- Your link and settings (`/me`): your link, a new link if it leaked (signs
  every browser out), your name and email, which emails you get, a password,
  passkeys, your feed and calendar addresses, and signing this browser out.

**Parties**
- Hosts plan a party (title, start and end, place, details in Markdown, how
  many plus-ones each guest can bring, an RSVP-by date, and an optional
  secret code), then edit, cancel or restore it. A new time or place puts a
  notice on the party and emails guests, with an optional message.
- The secret code (door, gate, buzzer) is shown only to invited guests, only
  on the party's page, until the party ends (12 hours after the start if it
  has no end). Never in emails, calendars or feeds: don't put codes in the
  details, which do go out. A host can say no code is needed instead, and
  the page tells guests so.
- Hosts invite people from the party's Invite page, one per line
  (`Name <email>`), with an optional note for the invitation email, or invite
  everyone from another party they hosted. With email on, invitations go out
  by email by themselves; without it, the page gives each new person's link
  to send. Inviting someone again who hasn't answered, 3 days or more after
  their last invitation, sends it again.
- Guests can ask the host to invite someone; hosts invite or decline.
- Who's coming: names of who's going (unless they keep their answer private),
  counts of maybe and can't make it, and a guest list download for hosts.

**On a party's page**
- RSVP (its own page): going, maybe or can't make it, plus-ones and their
  names, a note to the host, and keeping your answer private. After
  answering, "✓ Your RSVP is saved" shows at the top.
- Who's bringing what (its own page): add what you're bringing, claim what's
  still needed, or give it back. This is where "what are you bringing"
  goes, not the comments.
- Comments, the only form on the page: newest conversation first, replies
  under each in order. Reply to a comment, edit or delete your own (with
  an undo), or post privately (only the hosts see it, and they can answer
  just you). Hosts can make a comment an announcement: marked out among
  the comments, linked from the top of the party, and emailed to everyone.
- "Since you last looked" sums up what's new.

**Keeping up**
- Email (when the site has it): invitations, announcements, changes,
  replies to your threads (one per thread until you look again), a reminder
  the day before, and an optional daily or weekly digest of comments. Each
  person chooses which they get.
- A personal feed (RSS/Atom) of comments and changes, and a calendar
  subscription of your parties, each at its own private address that can be
  reset separately.

**For whoever runs it** (`party-time`, run as `party-admin` here)
- `init` installs or reconfigures the service (all settings, PARTY_* in
  party-time.env); `guest`, `event`, `host`, `invite`, `rsvps`, `comments`,
  `rotate-link`, `email`, `css` and `snapshot` (a backup while it runs).
- Options include outgoing email, links that expire unused
  (PARTY_LINK_DAYS), letting guests ask to host (PARTY_HOST_REQUESTS) and
  passkeys (PARTY_PASSKEYS).

## 0.1.0-rc6 (unreleased)

- Browser notifications (Web Push): guests turn them on per browser on
  "Your link and settings", and choose kind by kind, beside email, what
  they're told about: invitations, announcements, changes, day-before
  reminders, replies and invite requests. They reach a browser even with
  the site closed, stop when that browser signs out, and need HTTPS.
  `PARTY_PUSH` (asked by `party-time init`, on by default) turns them off
  for the site; the site's key is made on first start and kept in the
  database. A browser whose notifications were blocked in its settings is
  forgotten the next time it opens "Your link and settings" (or the next
  time a push to it is refused), and one holding a subscription from an
  older site key quietly gets a new one there.
- `party-time push show` says how many browsers have notifications on;
  `push new-key` replaces the key they're signed with (say, after a
  snapshot got out). Every browser's notifications stop until its guest
  next opens "Your link and settings", which renews them without asking.
- `party-time push test --guest ID` sends a test notification to each
  browser that guest has them on in and says how each went, forgetting
  any that had turned them off.
- `snapshot` saves its file readable only by you: it holds every guest's
  link and sign-ins, and the key browser notifications are signed with.
- Announcements by email are their own choice now, apart from changes
  (guests who turned change emails off keep announcements off).

- Reply opens its own box under the thread it answers, with the cursor
  already in it, instead of turning the comment box at the top into a
  reply. The comment box at the top stays as it was.

- Each party on the events page (and past events) sits in its own
  bordered box, in every look, drawn in the look's text colour so it
  stands out as much as the words do (white on axist's dark). Comments'
  and replies' left edges are drawn the same way. New, private and
  announcement comments take their colours from the look where it has
  them (its link, secondary and warning colours); private ones also have
  a dashed edge, so they stand apart in every look. Under magick it's framed like a grimoire
  page: a fine double rule, with ☾ ✦ ☽ breaking the top and a ✦ the bottom.

- Delete your own comments, from "Edit or delete". The party's page offers
  Undo straight after. Others see a deleted comment only while it has
  replies that aren't deleted, as "Message deleted", so the replies keep
  their place; otherwise it's gone. Its author still sees it, struck
  through, with Undo.
  Deleted comments leave feeds, digests, calendars and "new" counts, and
  `party-time comments` marks them.
- Announcements sit among the comments, with an amber border, instead of in
  boxes at the top of the party. The top links to the latest ("Jump to the
  latest announcement") and, when there are more, to a page of all of them;
  each announcement links to the one before it. Links into folded older
  comments open them.

- A host inviting someone who's already invited sends the invitation again
  ("Still invited: …") if they haven't answered and the last one went out
  3 days ago or more, in case it never reached them. Sooner than that, or
  once they've answered, it's still "Already invited", and the page now
  says when inviting again would resend.

## 0.1.0-rc5

- Eight more looks for `party-time css set`: classless, spcss, sumi,
  bahunya, magick, axist, mercury and fieber. Each follows the visitor's
  Auto, Light or Dark choice.
- Every look's stylesheet is pinned to a version, so a framework's new
  release can't change the site by itself (Sakura and MVP weren't).
- The Theme button is readable under frameworks with a small base font.
- Simple, MVP and magick headers take less room, so the party starts near
  the top, and their centred titles no longer wrap around the Theme button
  on phones.
- Every page shows the party-time version at the bottom, and
  `party-time --version` prints it.
- The secret code is now "Door, gate or buzzer code" on the party form,
  with a "No code needed" box: the party's page then says so, so guests
  don't go looking for one. A host who sets neither sees a reminder on
  their party, and the details box says it goes out in emails and feeds.
- `event add` and `event edit` take `--door-code` and `--no-code`, so the
  CLI can set them too.
- `party-time init` on a machine with an earlier install but no database
  asks for the default host again. It used to assume an upgrade, because
  it couldn't see into the data directory, and finish with no database
  and the service stopped. It now checks with sudo, and the install step
  asks too if it finds no database. `init --defaults`, and `init
  --answers` without a "default_host", stop and say so instead.
- "Read them" in the "Since you last looked" note goes to the first new
  comment, not the comment form above them all.

## 0.1.0-rc4

- Passwords: optional, set on Your link and settings; sign in with your
  email and it. Ten wrong in a row pause it for 15 minutes.
- Secret code on a party, for the door: guests see it on the page until the
  party ends.
- Invitations can carry a note from the host; the invite page says the
  invitations were emailed.
- Edit your own comments. Comments show newest conversation first, replies
  in order under each, with the comment box at the top.
- Reply emails: one per thread until you look at the party again.
- "✓ Your RSVP is saved" at the top of the page, and confirmations on the
  bring list.
- Calendar and feed have separate addresses, reset separately.
- Names and party titles up to 4096 characters.
- After you get a new link, the page says your passkeys were removed too.
- A party's comments address (`/events/<n>/comments`) opens the party's
  comments instead of a "not found" page.

## 0.1.0-rc3

- One form on a party's page (comments); RSVP, bring list, invite and ask
  each have their own page. The guest list folds away.
- Replies to comments, private threads with the host, and reply emails.
- Show who's going by name, with private RSVPs.
- Nothing anyone writes is cut short.

## 0.1.0-rc2

- Hosts plan, edit, cancel and restore their own parties; guests can ask to
  host.
- Email: invitations, changes, reminders, sign-in links, digests, and
  choosing which you get.
- Plus-ones, asking the host to invite someone, announcements, the bring
  list, notes to the host, "since you last looked".
- Sessions per browser, links that expire unused, passkeys.

## 0.1.0-rc1

- Invite-only parties with private links, RSVPs, comments, a calendar feed,
  and the interactive installer.
