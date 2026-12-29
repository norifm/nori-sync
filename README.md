# nori sync server

A small public relay for [nori](https://nori.fm), the music player. It lets the devices a person
paired talk to each other from anywhere, and it carries a jam's messages between its host and guests.
Devices encrypt every message before they send it. The server passes the messages on; it cannot read
them.

The server keeps rooms. Each room passes messages between its members, answers time requests, and can
keep one encrypted copy of a group's profiles. It also serves the pages that a jam invite and a share
link open. The public relay never carries music. On a private self-hosted server you can
[enable Jam audio](#relay-jam-audio) as a fallback.

[PROTOCOL.md](PROTOCOL.md) is the full protocol, enough to write a client.

There are two ways to run it, from one implementation:

| Shell | Where | Rooms | Store |
|---|---|---|---|
| [Cloudflare](#deploy-to-cloudflare) | A Worker and one Durable Object per room | Unloaded from memory while idle | The Durable Object's storage |
| [Self-hosted](#run-it-yourself-in-docker) | One small program, in Docker or not | All in one process | One file per room that stores something |

## What the server can see and store

| | Sees | Stores |
|---|---|---|
| A member's network address | While it is connected | Never. The limit on new rooms counts addresses in memory for one minute (self-hosted: under a hash keyed at random at each start) |
| Room names | Yes, the name is the room's address | Self-hosted: the file name is the SHA-256 of the name. Cloudflare: Durable Objects are named by it |
| How many members a room has, when messages pass and how large they are | Yes | No |
| Message contents | Encrypted by the devices; the server never looks inside | No |
| A group's kept copy | An encrypted blob and its size | Yes, if the group asked for one: the blob, the SHA-256 of its write secret, and when a member last connected; once the group turns it off, only a marker saying so instead of the blob. Deleted 8 weeks after the last connection. After a device is unpaired, an encrypted handoff to the group's new room replaces it, for 400 days after the last connection |
| Which devices left a group | An encrypted blob and its size, in a room of its own | Yes, once a device leaves, with or without a kept copy: the blob, the SHA-256 of its write secret, and when a device last connected to that room. Deleted 8 weeks after the last connection |
| Jam audio, only when enabled on a private server | Transfer times, sizes and opaque chunks | In process memory for up to 45 seconds. A read ticket links requests for the same chunk |
| A pairing (meeting) room | | When it opened, for 65 minutes |

The self-hosted server reports counts at `GET /stats`. On Cloudflare, the dashboard shows traffic
and the Worker logs refusals by reason. Leave invocation logs off. They can include request URLs,
and a room's URL contains its name and, on a server with an auth key, what lets a device in. If you run a reverse proxy, exclude `/room/` from access logs.

## Limits

The limits below apply to rooms. Each one refuses with a code the client
shows (see [PROTOCOL.md](PROTOCOL.md#refusals)). Change them with these variables: environment variables
for the self-hosted program, `[vars]` in `cloudflare/wrangler.toml` for Cloudflare.

| Variable | Default | What |
|---|---|---|
| `NORI_SYNC_MAX_FRAME` | 65536 | The largest frame a member may send, in bytes. A kept copy's save may be larger |
| `NORI_SYNC_MAX_KEPT` | 1048576 | The largest kept copy, in bytes. nori's clients count on the default |
| `NORI_SYNC_FRAMES_PER_MINUTE` | 240 | Frames per connection per minute. Twice as many close the connection |
| `NORI_SYNC_BYTES_PER_MINUTE` | 4194304 | Bytes per connection per minute, likewise |
| `NORI_SYNC_MAX_MEMBERS` | 20 | Members of a group room or a jam room. A meeting room always holds 2 |
| `NORI_SYNC_ROOMS_PER_MINUTE` | 30 | New rooms per network address per minute. Self-hosted only: on Cloudflare, set `limit` under `[[ratelimits]]` in `wrangler.toml` |
| `NORI_SYNC_MEETING_SECONDS` | 300 | How long a meeting room is open after its first connection |
| `NORI_SYNC_MEETING_CLOSED_SECONDS` | 3600 | How long a closed meeting room refuses connections |
| `NORI_SYNC_MEETING_JOINS` | 6 | How many connections a meeting room admits over its life (at least 2) |
| `NORI_SYNC_KEPT_SECONDS` | 4838400 | How long a kept copy outlives the last connection to its room (8 weeks) |
| `NORI_SYNC_RETIRED_SECONDS` | 34560000 | How long the handoff of a room a device was unpaired from outlives the last connection to it (400 days) |
| `NORI_SYNC_APP_LINK_FINGERPRINTS` | | SHA-256 fingerprints of the certificates nori's Android app is signed with, separated by commas. When set, `/.well-known/assetlinks.json` lets the app open `https://<server>/jam` and `https://<server>/share` links directly |
| `NORI_SYNC_APP_LINK_PACKAGES` | dev.nori.music | The Android apps those links open, separated by commas: a build of your own under another id |

The new-rooms limit is generous on purpose: a carrier or a campus puts thousands of people behind one
address. The limits per connection and per room do the real work.

## Run it yourself in Docker

```sh
docker compose up -d --build
```

The server then listens on port 8080 and keeps its stored rooms in the volume `nori-sync-data`. Put a
reverse proxy with TLS in front of it, because clients connect with `wss://`. With Caddy:

```
sync.example.com {
    reverse_proxy 127.0.0.1:8080
}
```

Behind a proxy, set `NORI_SYNC_TRUST_PROXY=1` so the server takes the client's address from
`X-Forwarded-For`. In nori, set the sync server to `https://sync.example.com`.

The program's own settings, besides the limits:

| Variable | Default | What |
|---|---|---|
| `NORI_SYNC_BIND` | `0.0.0.0` | The address to listen on |
| `NORI_SYNC_PORT` | `8080` | The port |
| `NORI_SYNC_DATA` | `data` (`/data` in Docker) | The folder for stored rooms |
| `NORI_SYNC_TRUST_PROXY` | off | `1`: the client's address is the last `X-Forwarded-For` entry |
| `NORI_SYNC_QUIET_SECONDS` | `100` | How long a jam's member may be silent before the server pings it. No answer within 15 seconds ends its connection. Group and meeting rooms wait three times as long |
| `NORI_SYNC_AUTH_HASH` | | Keeps the server to your own devices: see [Keep it to your devices](#keep-it-to-your-devices) |
| `NORI_SYNC_JAM_AUDIO` | off | Set to `true` to [relay Jam audio](#relay-jam-audio). Requires `NORI_SYNC_AUTH_HASH` |
| `NORI_SYNC_DEBUG_EVENTS` | off | `1`: one `room event` line for each event a room handles. For the conformance suite |

Without Docker: `cargo run --release -p nori-sync-server`.

### Keep it to your devices

Without this, anyone who knows the address can use the server. An auth key keeps it to you, and a device
that has it needs no pairing.

1. Make a key:

   ```sh
   docker compose run --rm nori-sync auth-key
   ```

   Without Docker: `cargo run --release -p nori-sync-server -- auth-key`. It prints the key and a
   setting. Save the key where you keep passwords, because the server never has it.
2. Give the server the setting it printed, `NORI_SYNC_AUTH_HASH=…`, and restart it.
3. In nori on each device, set the sync server's address and type the key under **Auth key**. The device
   joins your group and gets its profiles, also while your other devices are off.

People you invite to a jam need no key: a jam that one of your devices started is open to whoever has its
link.

The setting is no secret. It lets nobody in and helps nobody read what your devices store.

If you lose a device, make a new key first, change the setting and type the new key on the devices you
still have. They stay paired, and the lost device can no longer connect. Then unpair it in nori on one of
them. The other way around, the lost device could use the old key to join again.

If a room file is unreadable at startup, the self-hosted server leaves it untouched and refuses
connections to that room. Other rooms remain available. Stop the server, back up the data folder,
restore the affected file from a known good backup and restart. Logs omit room names.

Each connection has a 4 MiB outgoing queue budget, raised to fit one frame if configured larger.
A full queue closes the connection. A socket write times out after 15 seconds.

### Relay Jam audio

Use this fallback when a listener cannot play a song with their own account or a share.
By default the host uploads encrypted audio. To save host bandwidth, you can also
[configure a music account](#fetch-from-your-music-server). The sync server sends a copy to
each listener. The public relay and Cloudflare Worker have no audio endpoint.

1. [Make the server private](#keep-it-to-your-devices). Keep the auth key on your own devices.
2. In your Compose file, add both settings under the `nori-sync` service, replacing the example
   hash with the value printed by `auth-key`. Run `docker compose up -d --build` again. For a
   native installation, set the same environment variables and restart the process.

   ```yaml
   environment:
     NORI_SYNC_AUTH_HASH: "<64 hex digits>"
     NORI_SYNC_JAM_AUDIO: "true"
   ```

3. Use HTTPS. Forward `GET`, `POST` and `OPTIONS` on `/jam-audio` to the same process, preserving
   `Authorization`, `Content-Type` and CORS headers. Allow request bodies up to at least 263,168
   bytes. If your public sync URL ends in `/sync`, forward `/sync/jam-audio` to `/jam-audio`.
   Disable proxy caching, disk buffering and logging of headers and bodies for this route.
4. Check the public URL. This command should print exactly `nori-jam-audio-v1`.

   ```sh
   curl -fsS https://sync.example.com/jam-audio
   ```

The host sends a private reply for each listener and each 256 KiB range, even when listeners
share an upload. With audio enabled, Jam connections authenticated with the server key get
2,400 frames per minute by default. Guests keep the usual 240. Setting
`NORI_SYNC_FRAMES_PER_MINUTE` overrides both limits. Keep room for playback updates and seeks.

Only devices with server access can authorize audio. Guests receive a separate read ticket for
each chunk. Anyone with a ticket can fetch that chunk until it expires. The server
sees transfer timing, sizes and connecting addresses. It keeps up to 32 MiB of chunks in RAM.
Chunks expire after 45 seconds and can disappear sooner under load or on restart. A busy server
can refuse uploads. Remove `NORI_SYNC_JAM_AUDIO` and restart to disable the route and clear all
tickets. The same check then returns HTTP 404.

### Fetch from your music server

To keep the host’s phone out of the audio path, enable [Jam audio](#relay-jam-audio) above
and add these settings under the same service’s `environment`. Set `MUSIC_USER` and
`MUSIC_PASSWORD` in your deployment environment. Keep them out of source control.

```yaml
NORI_SYNC_MUSIC_URL: "https://music.example.com"
NORI_SYNC_MUSIC_USER: "${MUSIC_USER:?set MUSIC_USER}"
NORI_SYNC_MUSIC_PASSWORD: "${MUSIC_PASSWORD:?set MUSIC_PASSWORD}"
```

- For Navidrome, Gonic and other Subsonic servers, use the base URL without `/rest`.
  For Jellyfin, also set `NORI_SYNC_MUSIC_KIND: "jellyfin"`.
- If the relay uses `http://navidrome:4533` on a private Docker network, put that address
  in `NORI_SYNC_MUSIC_URL` and set `NORI_SYNC_MUSIC_PUBLIC_URL` to the address in the
  host’s music profile. Include any path prefix. Use HTTPS across untrusted networks.
- You can use your own login. Prefer a restricted account with access to the music you
  want to share. **Anyone with the private sync key can request tracks as that account.**
  Reserve the key for trusted devices. Listeners need only the Jam invite.

Run `docker compose up -d --build` and check `curl -si https://sync.example.com/jam-audio`.
The header `X-Nori-Jam-Source: fetch-v1` means the relay is configured. Login happens on the
first matching request. To verify playback, use a listener without its own login, a usable
share or a LAN route. The music server should receive range requests from the relay. Keep
query strings and authorization headers out of logs.

The host must stay connected. It authorizes each new range for an admitted listener. The relay
receives the profile addresses, track ID and offset, reads up to 256 KiB from the configured
server and returns a ticket to the host. The listener uses that ticket over HTTPS. The relay
can read this audio. Guests receive neither the music login nor the sync key.

If the profile differs, sign-in fails or the server cannot serve the range, the host can still
upload encrypted audio. Remove the `NORI_SYNC_MUSIC_*` settings and restart to use only uploads.

## Deploy to Cloudflare

Changes to nori's public relay go through a pull request to `main`. The required `check` job
tests both implementations locally in CI. After merge, [Check and deploy](.github/workflows/deploy.yml)
checks the merged revision and deploys it to [sync.nori.fm](https://sync.nori.fm/).
Verify the production job for that commit and check the protocol version returned by `GET /`.

### Deploy your own Worker

You need a Cloudflare account, Rust with the `wasm32-unknown-unknown` target
(`rustup target add wasm32-unknown-unknown`) and Node.js.

1. In `cloudflare/wrangler.toml`, change `routes` to a domain on your account. It names nori's public
   server, `sync.nori.fm`, and its legacy alias, `sync.norifm.com`. Without `routes` the server answers at `nori-sync.<account>.workers.dev`.
2. Optionally set the limits under `[vars]`, and `NORI_SYNC_AUTH_HASH` to
   [keep it to your devices](#keep-it-to-your-devices).
3. Deploy:

   ```sh
   cd cloudflare
   npm ci
   npx wrangler login
   npx wrangler deploy
   ```

The first build installs `worker-build` into `cloudflare/.tools`. `worker`, `worker-build` and
`wrangler` are pinned together; update them together.

The Worker uses a SQLite-backed Durable Object for each room. This works on Workers Free.
If you reach a daily limit, devices can still talk directly on the same network. The relay can
refuse connections with `daily_limit` or fail the handshake if the Worker itself cannot run.
The daily limits reset at 00:00 UTC.

### What Cloudflare bills

Each connection costs one Worker request and one Durable Object request. Each alarm costs one
Durable Object request. For billing, Cloudflare counts 20 incoming WebSocket messages as one
Durable Object request. The dashboard shows the actual message count. Outgoing messages and
WebSocket protocol pings are free.

Rooms can hibernate between events. An idle connection costs no duration, even before Cloudflare
unloads the room. A browser's text `ping` gets an automatic response without waking the room.
For a conservative request estimate, include those text frames in the incoming count.

| Budget | Workers Free per day | Workers Paid per month, before overages |
|---|---:|---:|
| Worker requests | 100,000 | 10 million |
| Worker CPU time | 10 ms per invocation | 30 million ms |
| Durable Object requests | 100,000 | 1 million |
| Durable Object duration | 13,000 GB-s | 400,000 GB-s |
| SQLite rows read | 5 million | 25 billion |
| SQLite rows written, including deletes and alarm writes | 100,000 | 50 million |
| SQLite storage | 5 GB total | 5 GB-month |

For example, take a device that connects 20 times and sends 240 frames a day. That uses 20 Worker
requests and 32 Durable Object requests. With the whole account available, the request budget on
Free covers **3,125 such devices a day** at the billing ratio. At 2,000 frames per device it covers
**833**. Cloudflare specifies the ratio for billing. Check the daily quota in your dashboard.
Counting every frame separately would give 384 devices in the first example.

Leave room for pairing, alarms, page views, reconnects and other Workers on the account. Check
storage too. A jam stores nothing. A group with a kept copy or an off marker writes one timestamp per reconnect.
Replacing an existing copy writes one row.

The Paid estimates use the first example for 30 days, with storage within the included amounts.
They assume 1 ms of Worker CPU per connection. Each connection, close or incoming frame adds 5 ms
of active room time. Check actual CPU, duration and usage in the dashboard before you rely on them.

| Daily active devices | Worker requests | Durable Object requests | Estimated monthly bill, including $5 plan |
|---:|---:|---:|---:|
| 1,000 | 600,000 | 960,000 | $5.00 |
| 10,000 | 6 million | 9.6 million | $6.35 |
| 100,000 | 60 million | 96 million | $47.35 |

At 100,000 devices the rooms use about 538,000 GB-s. Cloudflare rounds the excess duration up to
one million GB-s. Frequent reconnects increase both request counts. A timer that keeps one room
awake all day would use about 11,059 GB-s by itself.

See Cloudflare's [Workers pricing](https://developers.cloudflare.com/workers/platform/pricing/),
[Durable Objects pricing](https://developers.cloudflare.com/durable-objects/platform/pricing/)
and [limits per room](https://developers.cloudflare.com/durable-objects/platform/limits/).

## Check it

```sh
cargo test -j4 --workspace          # the room logic on a clock the tests move, the codec, the store
tools/conformance.sh self           # the suite against the self-hosted program
tools/conformance.sh docker         # against its Docker image
tools/conformance.sh cloudflare     # against the Worker in `wrangler dev`, locally
tools/conformance.sh self --auth    # with an auth key; any of the three takes it
```

The conformance suite (`crates/conformance`) speaks the protocol over real WebSockets and runs
unchanged against each shell, started with short limits. It checks connecting and refusals, members and
messages, member numbers, time, kinds and full rooms, frame and rate limits, keep-alive, silent members
(self-hosted only), a server with an auth key, the kept copy and its expiry, a meeting room's end, a jam room leaving nothing, a
room unloaded while idle carrying on (and that pings alone do not wake it), and the new-rooms limit.

To check concurrent reconnects alone, run `tools/conformance.sh cloudflare --only simultaneous_joins`
or replace `cloudflare` with `self`. It opens 24 rooms with five devices each and checks who joined,
who receives each broadcast and who gets the reply. The median and 95th percentile measure a
round trip through the local server with all 24 rooms active. Internet latency and the time it
takes a player to start audio are separate.

## Layout

| Path | What |
|---|---|
| `crates/room` | The room logic, platform-free: members, delivery, kinds and lifetimes, limits, time, the kept copy, the frames, the invite page and the share page |
| `crates/server` | The self-hosted program |
| `crates/conformance` | The conformance suite |
| `cloudflare` | The Worker and its Durable Object; its own Cargo workspace, built to WebAssembly |
| `tools/conformance.sh` | Starts a shell and runs the suite against it |

The license is MIT: see `LICENSE`.
