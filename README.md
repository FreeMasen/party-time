# Party Time

A self-hosted party planning and invitation platform.

## Features

### Configurable Authorization

The app supports authorizing guests from something as simple as invite links to passwords and passkeys

### Flexible hosting and invites

Admins can enable guests to host their own events from the site. There is also an option to allow
invited guests to request someone be invited (for when those +1s become regulars).

### What to bring list

Guests can list what they are going to be brininging

### Comments

Guests can leave comments on the events and comments support replies and private messages to the
hosts. Hosts can mark their comments as anouncements.

### Secret Codes

A hidden by default and expiring fields on each event for things like door codes or phone numbers
to call when arriving.

### Customizable Style

Multiple styles are provided out of the box, an admin can choose from a handuful of styles and
it supports any CDN hosted "classless" stylesheets.

### Subscriptions

The service offers a handful of methods for guests to subscript

- RSS: A unique RSS feed that will include all comments and invitations
- iCal: A unique .ics url that will include all of the invitations
- Email: If the service is configured with outgoing email enabled
- Web Push: If the service is configured with web push enabled

For both the email and push notifications, guests have per-category control to enable/disable
notifications.


## Installing

Currently, installing is only supported on linux sytems and will create a systemd service.

```shellsession
# -L will follow redirects to the actual location
curl -L https://github.com/FreeMasen/party-time/releases/download/v0.1.0-rc6/party-x86_64-unknown-linux-gnu.tar.xz \
 -o party-time.tar.xz
tar -xf ./party-time.tar.xz
# This will request elevated permissions and prompt you for the initial configuration
./party-x86_64-unknown-linux-gnu/party-time init
```

### Configuration Options

- Public URL: the baseurl to use when building links
- proxy: which proxy to use
  - None
  - Haproxy
  - Nginx
  - Caddy
  - Apache
- Tls: how to handle TLS
  - None
  - Certbot
  - manually managed files
- Timezone: what time zone to use for events
- rsvp grace period after the event ends
- listen: The address to listen on
- admin port: The port to listen on for the admin endpoints used by the CLI (this is always bound to 127.0.0.1)
- prefix: where to write the binary
- app_dir: where to write the css, html and templates
- data_dir: where to write the config and database files
- config_dir: where to store the config env file
- service_user: which system user to run the app as (defaults to creating a `party` user)
- email: how should the app handle sending email
  - don't
  - smtp
    - local
    - remote
    - secured
- host requests: If guests can request hosting permissions
- link days: days unused links are valid
- passkeys: if we should enable passkey login
- push: if the site should offer webpush

## Admin

The default install will create a `party-admin` wrapper that will act as the configured user and
allow for updating configuration, fetching data, and creating a backup.

```shell
  init         Install party-time as a service: asks where and how (reverse proxy, TLS, ...) 
               with sensible defaults, then installs with sudo. Rerun it to upgrade or change the answers
  serve        Run the web server and the local admin API
  css          Show or change the site's CSS framework. Takes effect immediately
  push         Browser notifications (PARTY_PUSH): how many browsers have them on, a test one, or a new key for them
  host         Add or remove an event's hosts
  event        Manage events
  guest        Manage guests
  email        Outgoing email (set up with `party-time init`, or PARTY_EMAIL and friends in party-time.env)
  invite       Invite a guest to an event and print their link. Each guest has one link that shows all of their events
  rsvps        Show who's coming to an event, with their links
  comments     Show every comment on an event, private ones included
  snapshot     Save a backup of the database as a .tar.xz, while the server keeps running. 
               Restore by stopping the server, deleting any leftover .wal file next to the database, and extracting it in 
               place of the database file. Keep it private (it's saved readable only by you): 
               it holds every guest's link and sign-ins, and the key browser notifications are signed with
  rotate-link  Give a guest a new link. Their old link stops working, and every browser they were 
               signed in on is signed out
  help         Print this message or the help of the given subcommand(s)
```
