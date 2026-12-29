# The nori sync protocol, version 3

This page is the whole contract between a client and a nori sync server. A client written from it alone
can use either shell, the Cloudflare Worker or the self-hosted program. The optional
[Jam audio endpoint](#jam-audio) is exclusive to private self-hosted servers.

The server keeps rooms. Members of a room send each other opaque binary payloads through it. The server
never looks inside a payload, stores none and replays none. It also answers time requests, keeps one
opaque blob for a group room if asked, and serves the pages that a jam invite and a share link open.

## Connecting

A member opens a WebSocket to:

```
GET /room/<name>?v=3&kind=<kind>[&auth=<access>]
```

over `wss://` (or `ws://` for a local server). The query's order does not matter. Other query
parameters are ignored.

| Part | Value |
|---|---|
| `<name>` | The room's name: exactly 43 characters of base64url without padding (`A-Z a-z 0-9 - _`), which is 32 bytes. The client makes it (random, or a one-way fingerprint of a key). Whoever knows it can join, so it is a secret; the server never logs it. The one exception is the meeting room of a short pairing code, named from the code's four public characters: anyone can guess it, and the clients' key exchange in it, not its name, keeps the pairing safe (see [Kinds of room](#kinds-of-room)) |
| `v` | Use `3`. The server refuses a missing or unsupported version with `version_unsupported` |
| `kind` | `group`, `meeting` or `jam` (below). Missing or another value: `bad_request` |
| `<access>` | What a device presents to a [private server](#a-private-server). Other servers ignore it |

The server always completes the WebSocket handshake, also to refuse: it then closes at once with a
close code from [Refusals](#refusals), so that a browser, which cannot read an HTTP status, still learns
why. When the server cannot run at all (Cloudflare's own daily limit for the Worker), the handshake fails
with an HTTP error instead (often 429 or 503). A client treats that as `unavailable`.

When the server admits the connection, its first frame is a `welcome`.

### Kinds of room

The kind is chosen by the connection that opens the room. A connection that asks for another kind while
the room exists is refused with `wrong_kind`.

| Kind | For | Members | Lifetime |
|---|---|---|---|
| `group` | A person's paired devices | at most 20 | Lives as long as it has members. It may hold one kept copy, which outlives the members (see [The kept copy](#the-kept-copy)) |
| `meeting` | Pairing a new device | at most 2, and 6 connections over its life | Opens at its first connection and closes 5 minutes later: every connection is closed with `room_closed`. For 1 hour after that, a new connection is refused with `room_closed`; then the name is free again. A connection after its sixth is refused with `room_closed` too, while the members stay |
| `jam` | A jam's host and guests | at most 20 | Lives while it has members. When the last member leaves, nothing of it is left, so the next connection opens it again |

The numbers are the defaults of the public server; a server may set others and states its own in the
`welcome`.

A room "exists" for `wrong_kind` while it has members, a group room also while it holds a kept copy, and a
meeting room until its hour after closing ends.

A client pairing by a short code that a person types meets in a meeting room named from part of that code,
which only has about a million names. The other part never reaches the server: the two devices run a
password-authenticated key exchange with it in the room, and each wrong guess costs a code. The limit on
connections keeps anyone from trying one room again and again; the server needs no other rule for it.

## A private server

A server someone runs for their own devices can have an **auth key**. The operator makes it with
`nori-sync-server auth-key` and types it into nori on each device. The server is given only a hash
(`NORI_SYNC_AUTH_HASH`), so it can tell the operator's devices from others and still read nothing.

A connection without the right `auth` is refused with `auth_required`, with one exception: it may join a
`jam` room that has members. So a device of the operator opens a jam, and whoever got its link joins.

**The key's text** is 25 characters from `23456789ABCDEFGHJKMNPQRSTUVWXYZ` (31 of them), written as five
groups of five joined with `-`. The first 24 are random. The last checks them: it is the character at the
first byte of SHA-256 of the 24 characters, modulo 31. A client takes the text in any case, with or
without `-` and spaces, and refuses one whose last character is wrong before it connects.

**What is made from it** is HKDF-SHA256 (RFC 5869) without a salt, over the 25 capitals as ASCII, 32
bytes for each `info`:

| `info` | What |
|---|---|
| `nori sync access` | As base64url without padding (43 characters), it is the `auth` of every connection. `NORI_SYNC_AUTH_HASH` is the SHA-256 of these 43 characters, as 64 hex digits |
| `nori sync home room` | The home room's name, as base64url |
| `nori sync home seal` | The key that seals the home room's kept copy |
| `nori sync home secret` | The write secret of the home room's kept copy |

Only the first concerns the server. For example:

```
auth key            34567-89ABC-DEFGH-JKMNP-QRSTH
auth                s8jlUKVH7Bn_gdKo0u2nb_XQh7pUYqKs-wGrFjQ4ts0
NORI_SYNC_AUTH_HASH 467835d65be3b02da88549bac551baf8e92939a384b12ce15bcb939b46cbb0bc
```

**The home room** is how a device finds the operator's group without pairing. It is an ordinary `group`
room whose kept copy names the group's key, sealed. A device with the auth key reads the copy, and joins
that group, starting from the group's own kept copy, so no other device has to be connected. When there is
no copy, it stores one that names its own group, with `kept_swap` in place of nothing, so of two devices
that start together one makes the group and the other finds it. When a device's removal gives the group a
new key, a remaining device replaces the copy. Each device reads it once a week, which keeps it from
expiring.

A device keeps the auth key with its group. Whoever holds a lost device therefore holds the auth key too.
Give the server and the remaining devices a new one first, then unpair the lost device: unpaired first, it
could read the group's new key in the home room.

## Frames

Everything except keep-alive is a **binary** frame. The first byte is the frame's tag. Integers are
big-endian. `u16` is 2 bytes, `u32` 4, `i64` 8 (two's complement). Times are microseconds since
1970-01-01 UTC on the server's clock. `payload` and `blob` are the rest of the frame, possibly empty.

A frame is at most `max_frame` bytes, tag included (65,536 by default, stated in the `welcome`). A
`kept_put` or `kept_swap` may be larger, by as much as its blob needs (see [The kept copy](#the-kept-copy)),
and so may the `kept` answer.

### From a member to the server

| Tag | Name | Body after the tag | The server answers |
|---|---|---|---|
| `0x01` | `send_all` | `payload` | Nothing. Every other member gets a `message` |
| `0x02` | `send_to` | `u16 member`, `payload` | Nothing. That member gets a `message`. Refused with `no_member` when no such member is in the room, or when it is the sender |
| `0x03` | `time` | `i64 t1`: the member's own clock, returned unchanged | `time` |
| `0x04` | `kept_get` | nothing | `kept` |
| `0x05` | `kept_put` | 32 bytes `secret`, `blob` | `done` (`0x05`) or `refused` |
| `0x06` | `kept_delete` | 32 bytes `secret` | `done` (`0x06`) or `refused` |
| `0x07` | `kept_swap` | 32 bytes `secret`, `u8 replaces` (0 nothing stored, 1 a copy, 2 no copy, turning keeping one on, 3 retire with backup off, 4 retire with backup on), when 1 the copy's 32-byte SHA-256, when 2 the 32-byte off marker, then `blob` | `done` (`0x07`), `kept` state 3 for retirement, or `refused` |
| `0x08` | `kept_off` | 32 bytes `secret`, 32 bytes `marker`, optional 32-byte copy SHA-256 | `done` (`0x08`) or `refused` |

`kept_get`, `kept_put`, `kept_delete`, `kept_swap` and `kept_off` work only in a group room. In another room, and for any frame
that does not parse (an unknown tag, a body too short), the server closes the connection with
`bad_request`. A text frame other than `ping` is also `bad_request`.

### From the server to a member

| Tag | Name | Body after the tag |
|---|---|---|
| `0x80` | `welcome` | `u8 version` (3), `u8 kind` (1 group, 2 meeting, 3 jam), `u16 you`, `u32 max_frame`, `u32 messages_per_minute`, `u32 bytes_per_minute`, `u16 max_members`, `i64 closes_at` (a meeting room: when it closes; other rooms: 0), `u16 count`, then `count` × `u16 member`: the others in the room now |
| `0x81` | `joined` | `u16 member` |
| `0x82` | `left` | `u16 member` |
| `0x83` | `message` | `u16 from`, `u8 to` (0 everyone, 1 you alone), `payload` exactly as sent |
| `0x84` | `time` | `i64 t1` (as sent), `i64 t2` (when the request arrived), `i64 t3` (when the answer left) |
| `0x85` | `kept` | `u8 state` (0 empty, 1 copy, 2 off, 3 retired), then the `blob` for 1 or 3, or the 32-byte marker for 2 |
| `0x86` | `done` | `u8 tag` of the request it answers (`0x05` or `0x06`) |
| `0x87` | `refused` | `u8 tag` of the refused request, `u16 code`, `u32 retry_after_ms` (0 when waiting does not help) |

A server may add tags in a later version only with a new `v`. A client ignores nothing silently: an
unknown tag from a server speaking `v=3` is a bug.

### Removing a device (v3)

A group member sends a nonempty encrypted handoff in `kept_swap` with `replaces` 3 or 4.
Both require the room's write secret. Mode 4 is refused with `kept_off` when an opt-out is
stored. The client can retry with backup disabled.

The relay atomically replaces the old copy or opt-out with the handoff and sends it as
`kept` state 3 to every member, including the sender, instead of `done`. These connections
can no longer send or change the room. Future connections receive the same handoff immediately
after `welcome` and cannot participate. The handoff has the kept copy's inactivity lifetime.
The new room address and group key stay encrypted.

### Members

The server gives each admitted connection a member number, 1 to 65,535. A number is not given again
while the room has members, so a `send_to` never reaches the wrong device. (After 65,535 joins without
the room ever being empty, the server takes the lowest free number.) When the room has been empty,
numbering may start again. Numbers mean nothing outside one room and one stay in it; a reconnecting
device gets a new number and says who it is inside its own payloads.

Order, for each member: its `welcome` comes first; then every `joined`, `left` and `message` in the order
the server handled them. A new member is announced with `joined` to the others after its `welcome` is
sent. A member that closes, or that the server closes, is announced with `left` to the rest.

`message` frames are not stored: a member that is not connected misses them. A sender does not get its
own `send_all` back.

### Time

`time` lets a client set its clock by the server's, as NTP does. The member sends its clock as `t1`, notes
its clock again as `t4` when the answer comes, and takes the server's offset as
`((t2 - t1) + (t3 - t4)) / 2`, with the round trip `(t4 - t1) - (t3 - t2)`. Of several exchanges, the one
with the shortest round trip is the most accurate.

On Cloudflare, `t2` equals `t3` and both have millisecond resolution (the platform's clock moves only
between events). The self-hosted server gives microseconds.

Ask a few times when joining (for example 4 to 8 exchanges) and rarely after (every few minutes while a
jam plays). Every request is a billed incoming message on Cloudflare: never use `time` as a heartbeat.

### The kept copy

A group room can hold one opaque `blob` of at most `max_kept` bytes (1 MiB by default), the group's
encrypted profiles. A larger one is refused `too_large`. The server sees only its length. Clients count
on the default: the `welcome` does not state it.

- `kept_put` with no copy stored: the server stores the blob and the SHA-256 of `secret`. The secret is
  the write secret from then on; the server never stores it, only its hash.
- `kept_put` with a copy stored: the `secret` must hash to the stored one, or the answer is
  `refused` `wrong_secret`. A match replaces the blob.
- `kept_delete`: the same check; a match deletes the blob and the secret's hash, so the next put sets a
  new secret. Deleting when nothing is stored answers `done`.
- `kept_swap`: a `kept_put` that names what it replaces, so a device never overwrites a copy it did not
  read. The secret is checked as for `kept_put`. The blob is stored only when `replaces` matches: 0 when
  nothing is stored and the copy was not turned off, 1 with the SHA-256 of the stored blob, 2 when no
  blob is stored and any off marker matches the one supplied. Otherwise the answer is `refused` `changed`, or `kept_off` while
  the copy is turned off: the device reads the copy again, merges it into its own and swaps again.
- `kept_off` checks the secret as for `kept_put`. An explicit opt-out omits the hash. A retry after reading
  a copy includes its SHA-256. A missing or different copy then returns `changed` with no write and the
  client reads again. On success the blob is deleted and an off marker is stored
  instead. While it is there, `kept_put` and every `kept_swap` except `replaces` 2 or 3 are refused
  `kept_off`, so a device that missed the change does not save the copy again. A `kept_swap` with
  `replaces` 2 must name the exact marker it removes. Clients use a distinct opaque marker for each
  opt-out so retrying a save after a lost reply cannot undo a later opt-out. `kept_get` returns the marker while off.
  A different marker requires fresh approval to re-enable. A version 1 empty marker reads as 32 zero bytes.
- `kept_get`: needs no secret. Any member of the group room may read it.
- A copy, or the off marker, is deleted 8 weeks after the last time any member connected to the room. While members are
  connected it is kept.
- A retirement is deleted 400 days after the last time anyone connected to the room: a device away longer than that finds the
  old room empty and does not learn where its group went.
- A group room that never puts a copy stores nothing at all.

The 32-byte secret is the client's choice, for example a key derived from the group key. Two puts at once
are applied in the order they arrive; the last one wins. Two swaps naming the same copy: the first is
stored, the second is refused `changed`. `kept_put` stays for clients that do not swap.

### Keep-alive

Idle WebSockets get closed by networks and by Cloudflare. A member keeps its connection up with:

- **WebSocket pings** (opcode 0x9), from every client that can send them. The server answers with a pong.
  On Cloudflare the platform answers without waking the room: no request is billed and no time is used.
- **The text frame `ping`**, from a browser, which cannot send WebSocket pings. The server answers with
  the text frame `pong`. On Cloudflare this is the room's automatic response: it does not wake the room
  and uses no billed time. Cloudflare's documents do not say whether it counts as an incoming message
  (1/20 of a request); at worst, one every 50 s costs 3.6 requests an hour.

Send one after about 50 s without traffic. Neither ping counts against the rate limits, and neither is a
member event: a room that only gets pings stays asleep.

Never send anything else on a timer. Cloudflare bills every incoming message.

A computer that sleeps or loses its network leaves without a close. The self-hosted server sends a
WebSocket ping after 100 s of silence in a jam room and after 5 minutes in other rooms, and ends the
connection if nothing comes back within 15 s. The others then get `left`. A client must answer pings, as
WebSocket libraries do by themselves.

The Worker does not ping, and Cloudflare need not notice either: a client whose process was frozen was
still a member of its jam room on sync.nori.fm 25 minutes later. So a member in the room may not be
there to answer. A client that waits for one decides by itself how long.

### Reconnecting

Cloudflare closes WebSockets when it updates its runtime (close code 1001, or 1006 without a close
frame). A client reconnects quietly after a random wait of 1 to 5 s, then backs off (doubling up to a few
minutes) while connecting fails. After a refusal, a client follows the refusal's advice below and does
not retry at once.

## Limits

Each admitted connection is told its limits in the `welcome`, all but the kept copy's.

| Limit | Default | What happens |
|---|---|---|
| Frame size | 65,536 bytes | Larger: `refused` `too_large`. Far larger (over 1 MiB, or a kept copy's save past `max_kept`): the connection may be closed with 1009 |
| Kept copy | 1 MiB | Larger: `refused` `too_large` |
| Frames per connection per minute | 240 | Over: `refused` `too_fast` with the wait until the minute ends. Twice over: closed with `too_fast` |
| Bytes per connection per minute | 4 MiB | As for frames |
| Members per room | 20 (2 in a meeting room) | Closed with `room_full` at connect |
| Connections a meeting room admits over its life | 6 | Closed with `room_closed` at connect |
| New rooms per network address per minute | 30 | Closed with `too_many_rooms` at connect. On Cloudflare each of its locations counts apart, so the limit is approximate |
| The server's daily budget (Cloudflare's free plan) | | Closed with `daily_limit` at connect; resets at 00:00 UTC |

Every binary frame a member sends counts against its per-minute limits, the refused ones too. The
minute is counted from the connection's first frame in it. Pings do not count.

Opening a room means connecting when it has no members. Rejoining a group room that still has members
does not open it.

## Refusals

A refusal is a normal state. Clients show it, keep working without the server (devices on one network
still talk directly) and try again later.

| Code | Name | Sent as | Meaning, and what a client does |
|---|---|---|---|
| 4000 | `bad_request` | close | The client sent something this version does not allow. A bug: report it, do not retry unchanged |
| 4001 | `version_unsupported` | close | The server does not speak this `v`. The client or the server needs an update |
| 4002 | `wrong_kind` | close | The room exists as another kind |
| 4003 | `room_full` | close | The room has its maximum of members |
| 4004 | `room_closed` | close | A meeting room past its 5 minutes, or past its connections. Make a new pairing code |
| 4005 | `too_many_rooms` | close | Too many rooms opened from this network address. Retry after a minute |
| 4006 | `daily_limit` | close | The server has used its daily budget. Retry after 00:00 UTC |
| 4007 | `unavailable` | close, or `refused` for a kept-copy request | The room or its store could not be reached. Retry after a backoff |
| 4008 | `too_large` | `refused` | A frame over `max_frame`. The frame was dropped |
| 4009 | `too_fast` | `refused`, then close | Over a per-minute limit. The frame was dropped; wait `retry_after_ms` |
| 4010 | `wrong_secret` | `refused` | A `kept_put` or `kept_delete` with a secret that does not match |
| 4011 | `no_member` | `refused` | A `send_to` to a member who is not in the room |
| 4012 | `changed` | `refused` | A `kept_swap` named a copy other than the one stored. Read it again, merge, swap again |
| 4013 | `kept_off` | `refused` | The group turned its kept copy off: a `kept_put`, or a `kept_swap` that does not turn it on, saves nothing |
| 4014 | `auth_required` | close | A [private server](#a-private-server), and no `auth` or a wrong one. Ask for the auth key. A jam's guest may have come before the host: retry after a backoff |

The close frame's reason is the code's name, for logs. Standard close codes can also come: 1001 (the
server is going away), 1006 (the network dropped), 1009 (a frame far too large), 1011 (a server error).

`refused` for `too_fast` is sent once per minute; further frames in that minute are dropped without an
answer, and a connection that sends twice its limit in a minute is closed.

## The invite page

The public player opens invitations at `https://app.nori.fm/jam`. The public relay redirects
`https://sync.nori.fm/jam` there with a 302 and no fragment in the Location header. The browser
carries the original fragment across the redirect. Self-hosted relays serve their own invite page,
or the operator can serve the web player at that address.

An invite link has this shape:

```
https://<player>/jam#s=<server>&k=<key>&h=<host>
```

| Part | Value |
|---|---|
| `<player>` | The public web app for the public relay, otherwise the operator's server including any path prefix |
| `s` | The sync server's address, percent-encoded (`https%3A%2F%2Fsync.example`) |
| `h` | The host's public verification key |
| `k` | The jam's key, as the client encodes it (base64url fits without escaping). The client derives the jam room's name from it |
| More `name=value` pairs | Allowed; the page passes them on unchanged |

Everything after `#` stays in the browser: the server never receives it.

The standalone invite page hands the fragment unchanged to the app.

| Where | How |
|---|---|
| Android | It navigates at once to `intent://jam?<fragment>#Intent;scheme=nori;package=dev.nori.music;end`, which opens nori as `nori://jam?<fragment>`. Its **Open in nori** button carries the same intent with `S.browser_fallback_url` set to where to get nori |
| Elsewhere | **Open in nori** is the link `nori://jam?<fragment>`. **Copy link** copies the whole invite link, for a client that takes a pasted link |
| Firefox, and Chrome and its kin on macOS and Windows | The page also navigates to that link once when it loads. These browsers say nothing when no app takes the link, so the page and its buttons stay. Chrome on Linux asks to open `xdg-open` whether or not nori is installed, and Safari reports a bad address, so there the button is the only way |
| No `s` or no `k` in the fragment | The page says the link is incomplete |

So an app receives `nori://jam?s=<server>&k=<key>&h=<host>[&...]`, the same query as today's octo-fiesta invite
(`/nori/jam#s=...&k=...`). A client accepts both the page link and the `nori://jam` link.

When the server is configured with Android app-link fingerprints (see the README), it also serves
`/.well-known/assetlinks.json` for `dev.nori.music`, or the packages it is configured with. An app that
declares `https://<server>/jam` or `https://<server>/share` as a verified app link then opens such links
directly, without the page.

## The share page

A link to a song, an album or a playlist opens at `/share`, served and redirected like `/jam`: the
public relay sends `https://sync.nori.fm/share` to `https://app.nori.fm/share`, and a self-hosted
relay serves its own page.

```
https://<player>/share#t=<kind>&i=<id>&n=<name>[&u=<address>]
```

| Part | Value |
|---|---|
| `t` | `s` for a song, `a` for an album, `p` for a playlist |
| `i` | The item's id in the sender's library, percent-encoded, at most 256 bytes |
| `n` | The item's name, percent-encoded. The page shows at most 200 characters of it |
| `u` | Optional: the address where the sender's server plays the item for anyone, percent-encoded. Only an `http` or `https` address of at most 2048 characters counts |

Anyone can write such a link, so the page treats every value as text. It shows the name, offers
**Open in nori** as `nori://share?t=...&i=...&n=...[&u=...]` built again from the checked values, and
offers **Play in the browser** only for a `u` that passed the check. It opens nori by itself where the
invite page does. On Android the button's fallback is `u` when there is one. The page loads nothing
and sends nothing: the item never reaches the server. A fragment without a known `t`, an `i` or an `n`
shows that the link is incomplete.

An app that receives the link opens the item when its library holds one with that id and name, and
otherwise opens `u` in the browser or says the item is not in the library.

## Jam audio

This optional HTTP endpoint is independent of the version 3 WebSocket protocol. Clients append
`/jam-audio` to the sync server base URL, keeping its path prefix. A self-hosted server exposes
it only with `NORI_SYNC_JAM_AUDIO=true` and a valid `NORI_SYNC_AUTH_HASH`. Enabling it without
private access is a startup error. Treat a missing endpoint or an unexpected probe response as
unsupported.

| Request | Response |
|---|---|
| `GET` without `Authorization` | 200, plain text `nori-jam-audio-v1` with no newline |
| `POST` with `Authorization: Bearer <access>`, `Content-Type: application/octet-stream` and 1 to 263,168 opaque encrypted bytes | 201, a fresh random 32-byte read ticket encoded as 64 lowercase hex digits, plain text with no newline |
| `GET` with `Authorization: Bearer <ticket>` | 200, the original bytes as `application/octet-stream`. A malformed, unknown, evicted or expired ticket returns 404 |
| `OPTIONS` | 204. CORS allows any origin, methods `GET, POST, OPTIONS` and headers `Authorization, Content-Type`, without cookies |

When a music account is configured, the probe also returns `X-Nori-Jam-Source: fetch-v1`
and exposes it to CORS. Older clients can continue to upload encrypted data.

A private writer may then send `POST` with the same access header and `Content-Type: application/json`.
The body is at most 8,192 bytes. For example,

```json
{"kind":"subsonic","servers":["https://music.example.com"],"id":"123","start":0}
```

The host checks membership, listening permission and the queue sequence. It supplies the
track ID and one or two profile base URLs. The server matches the kind (`subsonic` or
`jellyfin`) and at least one base, including its path, against the configured service or alias.
Only the configured upstream receives requests. The server reads original audio starting at
the unsigned byte offset, up to 262,144 bytes, under a four-second deadline.

Success returns 201 and JSON with `ticket` (same format as an upload) and `total` (file size
in bytes). The ticket reads the original audio, so use HTTPS. No encryption key accompanies
this ticket in the host’s private reply. A missing music configuration returns 415, malformed
JSON or invalid fields return 400, and mismatches or failed upstream reads return 502.
The host can fall back to an encrypted upload. A ticket never authorizes a POST.

When audio is enabled, the default frame limit for an authenticated Jam connection is 2,400
per minute. Guests and other rooms keep their normal limits. An explicit
`NORI_SYNC_FRAMES_PER_MINUTE` applies to every connection.

The writer uses the [private server access value](#a-private-server) from the WebSocket handshake.
Never put the access value or ticket in this endpoint's URL. Send only the ticket to listeners
through the encrypted Jam connection. A ticket authorizes repeated reads of just its chunk.
All responses from this endpoint have `Cache-Control: no-store`.

A missing or invalid writer credential returns 401. Wrong media type returns 415, an empty body
400, and an oversized body 413. A stalled upload times out after 15 seconds with 408. If the
server cannot allocate space or issue a ticket, it returns 503.

There is one in-memory budget of 32 MiB for all Jams, including uploads and outstanding reads.
Each chunk costs at least 16 KiB against it. The oldest chunks are evicted first. A ticket expires
45 seconds after storage, even if read repeatedly. No room membership or room storage is involved.
A restart discards every chunk.

## Other paths

| Path | What |
|---|---|
| `GET /` | One line identifying the server and protocol version, `nori-sync v3` |
| `GET /jam` | The invite page |
| `GET /share` | The share page |
| `GET /.well-known/assetlinks.json` | Android app links, when configured; 404 otherwise |
| `GET /stats` | Self-hosted only: the operator's counts, in Prometheus text format. Never anything about a user |

Everything else is 404.
