# voiceapi

A small, reliable service that fully owns a GSM modem and exposes a curated SMS
API over a WebSocket. Clients never send raw AT commands — voiceapi hides all AT
sequencing, parsing, and error mapping behind a closed set of operations.

## Interface

- **Transport:** WebSocket (JSON messages) over TCP. Intended to sit behind the
  reverse proxy's TLS as `wss://` (Apache `mod_proxy_wstunnel`).
- **Single client at a time.** A second connection is rejected at connect with
  `already_connected` and closed — which also serves as a liveness signal.
- **Signed in.** Every operation except `health` and signing in needs a
  session token, sent as `Authorization: Bearer <token>` on the WebSocket
  handshake. See [Sign-in and users](#sign-in-and-users).
- **SQLite is the single source of truth** for all requests and errors. Nothing
  is logged to stdout in normal operation; the only stderr output is a fatal
  startup failure (DB or listener could not be opened).

### Operations

Requests carry a client-chosen `id` echoed back on the response.

| request | response |
|---------|----------|
| `{"id":1,"op":"list_sms"}` | `{"id":1,"ok":true,"messages":[{index,status,sender,timestamp,text}]}` |
| `{"id":2,"op":"read_sms","index":5}` | `{"id":2,"ok":true,"message":{...}}` |
| `{"id":3,"op":"delete_sms","index":5}` | `{"id":3,"ok":true}` |
| `{"id":4,"op":"health"}` | `{"id":4,"ok":true,"status":{modem,sim,started_at,uptime_s}}` |
| `{"id":5,"op":"list_errors","limit":20}` | `{"id":5,"ok":true,"errors":[{rowid,ts,severity,context,message,req_rowid}]}` |
| `{"id":6,"op":"get_config"}` | `{"id":6,"ok":true,"config":{"at_port":"/dev/ttyUSB2","pin_set":true}}` |
| `{"id":7,"op":"set_config","at_port":"...","pin":"1234"}` | same shape as `get_config` |
| `{"id":8,"op":"reconnect"}` | `{"id":8,"ok":true,"status":{...}}` |
| `{"id":9,"op":"check","at_port":"/dev/ttyUSB2"}` | `{"id":9,"ok":true,"check":{"port":"...","reply":"OK"}}` |

Sign-in and users:

| request | response | role |
|---------|----------|------|
| `{"op":"login_start","provider":"google"}` | `{"login":{verification_url,user_code,expires_in,interval}}` | none |
| `{"op":"login_poll"}` | `{"login":{"status":"pending",interval}}`, then `{"login":{"status":"done"},token,expires,user}` | none |
| `{"op":"whoami"}` | `{"user":{email,role},"session":{label,expires}}` | reader |
| `{"op":"logout"}` | `{}` (the token stops working) | reader |
| `{"op":"list_users"}` | `{"users":[{email,role,created,providers,sessions}]}` | admin |
| `{"op":"add_user","email":"...","role":"reader"}` | `{"user":{email,role}}` | admin |
| `{"op":"set_role","email":"...","role":"admin"}` | `{"user":{email,role}}` | admin |
| `{"op":"remove_user","email":"..."}` | `{}` | admin |
| `{"op":"issue_token","email":"...","label":"agent","days":365}` | `{token,expires,user,label}` | admin |

`health` needs no session. `list_sms` and `read_sms` need any signed-in user
(`reader`); everything else needs `admin`.

Errors: `{"id":N,"ok":false,"error":{"code":"...","message":"..."}}`
(`bad_request`, `not_found`, `modem_error`, `modem_not_ready`, `storage_error`,
`busy`, `already_connected`, `unauthorized`, `forbidden`, `not_configured`,
`provider_error`, `login_expired`).

`health` answers one question — is the modem ready. When something is wrong,
`list_errors` explains it: bring-up failures *and* failed requests (linked back to
the request via `req_rowid`), newest first. `limit` defaults to 20, max 200. It is
a plain database read, so it still answers while the modem is `not_ready`.

SMS index is the modem's native storage slot; `read_sms` marks a message read;
bodies are handled in text mode (`AT+CMGF=1`).

## Configuration (environment)

Only bootstrap settings and the sign-in secrets are environment variables —
they must exist before the database and listener do. The modem's AT port and SIM PIN are configured through
the API and persisted in the database.

| var | purpose | default |
|-----|---------|---------|
| `VOICEAPI_TCP_ADDR` | WebSocket listener bind address | `127.0.0.1:9500` |
| `VOICEAPI_DB` | SQLite database path | `./voiceapi.db` |
| `VOICEAPI_GOOGLE_CLIENT_ID`, `VOICEAPI_GOOGLE_CLIENT_SECRET` | Google OAuth client ("TVs and Limited Input devices"); without them Google sign-in is off | — |
| `VOICEAPI_ADMIN_EMAILS` | comma-separated emails whose first sign-in creates an admin | — |

### First run

The service starts with no modem configuration and reports `modem: not_ready`
(`list_errors` shows `AT port is not configured`). Sign in as an admin, then
configure it once:

```json
{"id":1,"op":"set_config","at_port":"/dev/serial/by-id/...","pin":"1234"}
{"id":2,"op":"reconnect"}
```

Config persists across restarts. `set_config` only changes the fields you supply;
`""` clears one. `reconnect` re-runs bring-up **asynchronously** (it can take ~50s
against an unresponsive modem) — poll `health` for the outcome, and a second
concurrent attempt returns `busy`.

### Finding the AT port

A module usually exposes several `ttyUSB` interfaces and only one answers AT
commands — and the numbering moves between reboots. `check` sends a fixed `AT`
(it is a reachability test, not AT passthrough) and reports the reply. Given
`at_port` it probes that device **without** changing the configuration, and it
works while the modem is `not_ready`, so candidates can be tried before
committing one. It fails in ~3s rather than the usual 10s timeout:

```sh
for p in /dev/ttyUSB*; do
  python3 -m voiceapi check -d "{\"at_port\": \"$p\"}" >/dev/null 2>&1 \
    && echo "$p answers"
done
```

Then `set_config` the winner and `reconnect`. With no `at_port`, `check` probes
the configured port — reusing the live handle when the modem is already up, since
the device cannot be opened twice.

The PIN is never returned by the API (`get_config` reports only `pin_set`) and is
redacted from the request audit log. Since the database stores it, the file is
created with mode `0600`.

Modem bring-up runs on a background thread, so the listener answers `health`
immediately at startup. It is also non-fatal: `health` reports `modem` as
`initializing` while it runs, then `ready`, or `not_ready` if it failed (the
reason is recorded in the `errors` table).

## Sign-in and users

Authentication is the provider's, authorization is voiceapi's own.

- **Sign-in** uses the OAuth 2.0 device flow, run by the server, so a client
  needs no provider settings and no browser on its own machine.
  `login_start` returns a URL and a short code. You open the URL anywhere (a
  phone will do), sign in with Google and enter the code. The client then calls
  `login_poll` on the same connection until it returns `done`. Google is the
  first provider; others that speak OpenID Connect fit the same shape.
- **The ID token** comes straight from the provider's token endpoint over TLS,
  so voiceapi checks its claims (issuer, audience, expiry, verified email) and
  not its signature (OpenID Connect Core 3.1.3.7).
- **Users** are local, with role `admin` or `reader`. A user is linked to a
  provider account by the account's stable subject id on first sign-in, so a
  changed email does not lose the account, and a different account that claims
  the same email cannot take it over. Unknown people are refused and not
  recorded. The first admin comes from `VOICEAPI_ADMIN_EMAILS`; after that,
  admins add users with `add_user`. The last admin cannot be demoted and nobody
  can remove themselves.
- **Sessions** are voiceapi's own bearer tokens: 256 random bits, stored only
  as a SHA-256 hash, valid 30 days after a sign-in. `logout` revokes one.
  Tokens never appear in the request log.
- **Agents and scripts** get a long-lived token from an admin
  (`issue_token`), or on the host itself, which also works before any provider
  is configured:

  ```sh
  VOICEAPI_DB=/var/lib/voiceapi/voiceapi.db voiceapi issue-token you@example.com admin laptop
  ```

  It creates the user if needed and prints the token (default 365 days, at
  most 3650).

## Build & run

```sh
cargo build --release
VOICEAPI_DB=/var/lib/voiceapi/voiceapi.db \
  ./target/release/voiceapi
```

## Deploy

`.github/workflows/deploy.yml` deploys every push to `main` to a host
service slot: a self-hosted runner builds on the device (`deploy/build`, using
the host's Rust toolchain manifest) and switches `current` to the new release.
The slot gives the service `VOICEAPI_PORT` and `STATE_DIRECTORY`.
`deploy/start` listens on `0.0.0.0:$VOICEAPI_PORT`, because the TLS reverse
proxy runs on another host; the host firewall admits only that proxy. The
database lives in `$STATE_DIRECTORY`. The repository's Actions secrets
`VOICEAPI_GOOGLE_CLIENT_ID`, `VOICEAPI_GOOGLE_CLIENT_SECRET` and
`VOICEAPI_ADMIN_EMAILS` are written to the slot's `env` file, which only the
service can read.

`cargo test` covers the SMS response parsing (`+CMGL` / `+CMGR` / SCTS).

## Client

A dependency-free client ships with the repo — standard library only, so it
runs anywhere with Python 3, nothing to install. Run it from the repo root:

```sh
python3 -m voiceapi --url wss://example.org/api/voiceapi/ login
python3 -m voiceapi health
python3 -m voiceapi read_sms   -d '{"index": 3}'
python3 -m voiceapi set_config -d '{"at_port": "/dev/ttyUSB5", "pin": "1234"}'
python3 -m voiceapi reconnect
python3 -m voiceapi list_errors -d '{"limit": 5}'
```

`-d` takes a JSON object merged into the request. The endpoint defaults to
`ws://127.0.0.1:9500/` and is overridable with `--url` (or `VOICEAPI_URL`);
`wss://` is supported for going through the TLS reverse proxy. The operation name
is passed straight through, so the client needs no update when the server gains an
op.

`login` runs the sign-in and saves the session token to
`~/.config/voiceapi/token` (mode 0600; `--token-file` to change it); every
later call sends it. `--token` or `VOICEAPI_TOKEN` override the file, which is
how an agent passes a token from `issue_token`. `logout` revokes the token and
deletes the file.

Exit status is 0 when the response is `ok`, 1 otherwise — so it scripts:

```sh
python3 -m voiceapi health >/dev/null || echo "voiceapi is unhappy"
```
