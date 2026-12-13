//! voiceapi — a single-client WebSocket service that fully owns a GSM modem and
//! exposes a small, curated SMS API.

mod api;
mod auth;
mod serial;
mod sms;
mod store;

use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use chrono::Local;
use serde_json::{json, Value};
use tungstenite::Message;
use tungstenite::handshake::server::{Request, Response};

use api::{Access, ApiError, RequestBody};
use auth::{Provider, Role};
use serial::fatal;
use sms::ModemExecutor;
use store::{ModemConfig, Session, Store};

/// Cached service/modem status, reported by `health` without touching the modem.
struct Status {
    modem: String, // "initializing" | "ready" | "not_ready"
    sim: String,   // "READY" | "unknown"
    started_at: String,
    start: Instant,
}

type SharedStore = Arc<Mutex<Store>>;
type SharedStatus = Arc<Mutex<Status>>;
type SharedExec = Arc<Mutex<Option<ModemExecutor>>>;

fn now_iso() -> String {
    Local::now().to_rfc3339()
}

fn main() {
    let db_path = std::env::var("VOICEAPI_DB").unwrap_or_else(|_| "./voiceapi.db".to_string());
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("issue-token") {
        std::process::exit(issue_token_cli(&db_path, &args[1..]));
    }
    let bind_addr =
        std::env::var("VOICEAPI_TCP_ADDR").unwrap_or_else(|_| "127.0.0.1:9500".to_string());

    // 1. SQLite — the source of truth. If this fails there is nowhere to record
    //    the failure, so it is the one place we write to stderr and exit.
    let store: SharedStore = match Store::open(&db_path) {
        Ok(s) => Arc::new(Mutex::new(s)),
        Err(e) => {
            fatal("startup", &format!("cannot open SQLite {db_path}: {e}"));
            std::process::exit(1);
        }
    };

    // 2. Listener. Same bootstrap-gap rule.
    let listener = match TcpListener::bind(&bind_addr) {
        Ok(l) => l,
        Err(e) => {
            fatal("startup", &format!("cannot bind {bind_addr}: {e}"));
            std::process::exit(1);
        }
    };

    let status: SharedStatus = Arc::new(Mutex::new(Status {
        modem: "initializing".to_string(),
        sim: "unknown".to_string(),
        started_at: now_iso(),
        start: Instant::now(),
    }));

    // 3. Modem bring-up — non-fatal, and off the accept path so `health` stays
    //    answerable while the modem initializes.
    let exec: SharedExec = Arc::new(Mutex::new(None));
    let bringing_up = Arc::new(AtomicBool::new(false));
    spawn_bring_up(
        store.clone(),
        status.clone(),
        exec.clone(),
        bringing_up.clone(),
    );

    let providers = Arc::new(Provider::from_env());
    let admin_emails = Arc::new(auth::admin_emails_from_env());

    // Occupancy gate: only one client may hold a connection at a time.
    let busy = Arc::new(AtomicBool::new(false));

    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        let ctx = Ctx {
            store: store.clone(),
            status: status.clone(),
            exec: exec.clone(),
            bringing_up: bringing_up.clone(),
            providers: providers.clone(),
            admin_emails: admin_emails.clone(),
        };
        let busy = busy.clone();
        thread::spawn(move || handle_connection(stream, ctx, busy));
    }
}

/// Shared state handed to each connection.
#[derive(Clone)]
struct Ctx {
    store: SharedStore,
    status: SharedStatus,
    exec: SharedExec,
    bringing_up: Arc<AtomicBool>,
    providers: Arc<Vec<Provider>>,
    admin_emails: Arc<Vec<String>>,
}

/// Per-connection state: who the client is and any sign-in in progress.
struct Conn {
    peer: String,
    token_hash: Option<String>,
    pending: Option<PendingLogin>,
}

struct PendingLogin {
    provider: Provider,
    device_code: String,
    expires: Instant,
    interval: Duration,
    next_poll: Instant,
}

/// Open the port, unlock the SIM and put the modem into a known SMS state.
fn bring_up_modem(cfg: &ModemConfig) -> Result<ModemExecutor, String> {
    let port_name = cfg
        .at_port
        .as_deref()
        .ok_or_else(|| "AT port is not configured".to_string())?;
    let mut port = serial::open_port(port_name)?;
    serial::health_check(&mut port, cfg.pin.as_deref())?;
    serial::sms_init(&mut port)?;
    Ok(ModemExecutor::new(port, port_name.to_string()))
}

/// Run bring-up on its own thread and publish the outcome. Until it finishes,
/// `health` reports `modem: initializing` and modem ops return `modem_not_ready`.
/// Returns false if an attempt is already running.
fn spawn_bring_up(
    store: SharedStore,
    status: SharedStatus,
    exec: SharedExec,
    in_progress: Arc<AtomicBool>,
) -> bool {
    if in_progress
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return false;
    }

    thread::spawn(move || {
        if let Ok(mut st) = status.lock() {
            st.modem = "initializing".to_string();
            st.sim = "unknown".to_string();
        }
        // Drop any existing handle before reopening: serialport takes an exclusive
        // flock, so the old one would block reopening the same device.
        if let Ok(mut guard) = exec.lock() {
            *guard = None;
        }

        let cfg = store.lock().map_or_else(
            |_| Err("config unavailable".to_string()),
            |s| s.get_config(),
        );

        let outcome = cfg.and_then(|cfg| bring_up_modem(&cfg));
        match outcome {
            Ok(executor) => {
                if let Ok(mut st) = status.lock() {
                    st.modem = "ready".to_string();
                    st.sim = "READY".to_string();
                }
                if let Ok(mut guard) = exec.lock() {
                    *guard = Some(executor);
                }
            }
            Err(e) => {
                if let Ok(mut st) = status.lock() {
                    st.modem = "not_ready".to_string();
                }
                if let Ok(s) = store.lock() {
                    let _ = s.record_error(&now_iso(), "error", "bringup", &e, None);
                }
            }
        }
        in_progress.store(false, Ordering::Release);
    });
    true
}

fn handle_connection(stream: TcpStream, ctx: Ctx, busy: Arc<AtomicBool>) {
    let peer = stream
        .peer_addr()
        .map(|a| a.to_string())
        .unwrap_or_default();

    // The bearer token and the reverse proxy's client address come with the
    // handshake.
    let mut bearer: Option<String> = None;
    let mut forwarded: Option<String> = None;
    #[allow(clippy::result_large_err)] // the error type is tungstenite's
    let read_headers = |req: &Request, resp: Response| {
        let header = |name: &str| req.headers().get(name).and_then(|v| v.to_str().ok());
        bearer = header("authorization")
            .and_then(|v| v.strip_prefix("Bearer "))
            .map(|t| t.trim().to_string());
        forwarded = header("x-forwarded-for").map(str::to_string);
        Ok(resp)
    };
    let mut ws = match tungstenite::accept_hdr(stream, read_headers) {
        Ok(w) => w,
        Err(_) => return, // not a WebSocket client / handshake failed
    };
    let mut conn = Conn {
        peer: match forwarded {
            Some(f) => format!("{f} via {peer}"),
            None => peer,
        },
        token_hash: bearer.as_deref().map(auth::token_hash),
        pending: None,
    };

    // Reject a second connection at the door.
    if busy
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        let resp = api::error_json(None, &ApiError::already_connected());
        let _ = ws.send(Message::text(resp.to_string()));
        let _ = ws.close(None);
        return;
    }

    loop {
        match ws.read() {
            Ok(Message::Text(t)) => {
                let resp = process_message(t.as_str(), &mut conn, &ctx);
                if ws.send(Message::text(resp.to_string())).is_err() {
                    break;
                }
            }
            Ok(Message::Close(_)) | Err(_) => break,
            Ok(_) => {} // ping/pong/binary: ignore (tungstenite auto-answers pings)
        }
    }

    busy.store(false, Ordering::Release);
}

/// Parse, execute, persist, and produce the JSON response for one request.
fn process_message(text: &str, conn: &mut Conn, ctx: &Ctx) -> Value {
    let store = &ctx.store;
    let peer = conn.peer.clone();
    let peer = peer.as_str();
    let started = Instant::now();
    let ts_received = now_iso();

    let (id, body) = match api::parse_request(text) {
        Ok(v) => v,
        Err((id, e)) => {
            let safe = api::audit_unparsed(text);
            record_parse_failure(store, &ts_received, peer, id, &safe, &e, started);
            return api::error_json(id, &e);
        }
    };

    let op_name = body.op_name();
    let audit = api::audit_params(&body, text);
    let session = match &conn.token_hash {
        Some(hash) => store.lock().unwrap().session(hash),
        None => Ok(None),
    };
    let user_email = session.as_ref().ok().and_then(Option::as_ref).map(|s| s.user.email.clone());
    let rowid = store
        .lock()
        .unwrap()
        .insert_request(&ts_received, peer, id, op_name, &audit, user_email.as_deref())
        .ok();

    let result = session
        .map_err(ApiError::storage)
        .and_then(|session| check_access(body.access(), session))
        .and_then(|session| dispatch(body, session, conn, ctx));

    finish(store, id, op_name, rowid, started, result)
}

/// Let the request through if its session is good enough for the op.
fn check_access(access: Access, session: Option<Session>) -> Result<Option<Session>, ApiError> {
    match (access, &session) {
        (Access::Public, _) => Ok(session),
        (_, None) => Err(ApiError::unauthorized()),
        (Access::Admin, Some(s)) if s.user.role != Role::Admin => {
            Err(ApiError::forbidden("this operation needs the admin role"))
        }
        _ => Ok(session),
    }
}

fn dispatch(
    body: RequestBody,
    session: Option<Session>,
    conn: &mut Conn,
    ctx: &Ctx,
) -> Result<Value, ApiError> {
    let (store, status, exec) = (&ctx.store, &ctx.status, &ctx.exec);
    match body {
        RequestBody::Health => Ok(health_value(status)),
        RequestBody::ListSms => {
            run_modem(exec, |ex| ex.list_sms().map(|m| json!({ "messages": m })))
        }
        RequestBody::ReadSms { index } => {
            run_modem(exec, |ex| ex.read_sms(index).map(|m| json!({ "message": m })))
        }
        RequestBody::DeleteSms { index } => {
            run_modem(exec, |ex| ex.delete_sms(index).map(|()| json!({})))
        }
        RequestBody::LoginStart { provider } => login_start(ctx, conn, &provider),
        RequestBody::LoginPoll => login_poll(ctx, conn),
        RequestBody::Whoami => {
            let s = session.ok_or_else(ApiError::unauthorized)?;
            Ok(json!({
                "user": { "email": s.user.email, "role": s.user.role.as_str() },
                "session": { "label": s.label, "expires": s.expires },
            }))
        }
        RequestBody::Logout => {
            let s = session.ok_or_else(ApiError::unauthorized)?;
            store.lock().unwrap().delete_session(&s.token_hash).map_err(ApiError::storage)?;
            conn.token_hash = None;
            Ok(json!({}))
        }
        RequestBody::ListUsers => store
            .lock()
            .unwrap()
            .list_users()
            .map(|users| json!({ "users": users }))
            .map_err(ApiError::storage),
        RequestBody::AddUser { email, role } => {
            let role = parse_role(&role)?;
            let user = store
                .lock()
                .unwrap()
                .add_user(&email, role)
                .map_err(ApiError::bad_request)?;
            Ok(json!({ "user": { "email": user.email, "role": role.as_str() } }))
        }
        RequestBody::SetRole { email, role } => {
            let role = parse_role(&role)?;
            let s = store.lock().unwrap();
            if role != Role::Admin && is_last_admin(&s, &email)? {
                return Err(ApiError::forbidden("that would leave no admin"));
            }
            s.set_role(&email, role).map_err(ApiError::not_found)?;
            Ok(json!({ "user": { "email": email.to_lowercase(), "role": role.as_str() } }))
        }
        RequestBody::RemoveUser { email } => {
            let me = session.ok_or_else(ApiError::unauthorized)?;
            if me.user.email.eq_ignore_ascii_case(&email) {
                return Err(ApiError::forbidden("you cannot remove yourself"));
            }
            store.lock().unwrap().remove_user(&email).map_err(ApiError::not_found)?;
            Ok(json!({}))
        }
        RequestBody::IssueToken { email, label, days } => {
            let s = store.lock().unwrap();
            let user = s
                .user_by_email(&email)
                .map_err(ApiError::storage)?
                .ok_or_else(|| ApiError::not_found(format!("{email} is not a user")))?;
            let days = days.unwrap_or(auth::DEFAULT_TOKEN_DAYS).clamp(1, auth::MAX_TOKEN_DAYS);
            let (token, expires) = issue_token(&s, &user, &label, i64::from(days))?;
            Ok(json!({ "token": token, "expires": expires, "user": user.email, "label": label }))
        }
        // Pure database read: no modem executor, so it still answers while the
        // modem is not_ready — which is exactly when it is needed.
        RequestBody::ListErrors { limit } => store
            .lock()
            .unwrap()
            .recent_errors(limit.min(api::MAX_ERROR_LIMIT))
            .map(|errors| json!({ "errors": errors }))
            .map_err(ApiError::storage),
        RequestBody::GetConfig => config_json(&store.lock().unwrap()),
        // One lock for both the write and the read-back: std::sync::Mutex is not
        // reentrant, so re-locking here would deadlock the connection thread.
        RequestBody::SetConfig { at_port, pin } => {
            let s = store.lock().unwrap();
            s.set_config(at_port.as_deref(), pin.as_deref())
                .map_err(ApiError::storage)
                .and_then(|()| config_json(&s))
        }
        // Asynchronous: bring-up can take ~50s, and this connection is the only
        // one served, so the client polls `health` instead of blocking here.
        RequestBody::Check { at_port } => check_modem(store, exec, at_port),
        RequestBody::Reconnect => {
            if spawn_bring_up(
                store.clone(),
                status.clone(),
                exec.clone(),
                ctx.bringing_up.clone(),
            ) {
                Ok(health_value(status))
            } else {
                Err(ApiError::busy("bring-up already in progress"))
            }
        }
    }
}

/// Persist the outcome of a request and build its response.
fn finish(
    store: &SharedStore,
    id: Option<i64>,
    op_name: &str,
    rowid: Option<i64>,
    started: Instant,
    result: Result<Value, ApiError>,
) -> Value {
    let (resp, ok, error_code) = match result {
        Ok(payload) => (api::ok_json(id, payload), true, None),
        Err(e) => {
            if let Ok(s) = store.lock() {
                let _ = s.record_error(&now_iso(), "error", op_name, &e.message, rowid);
            }
            let code = e.code.clone();
            (api::error_json(id, &e), false, Some(code))
        }
    };

    if let Some(rid) = rowid {
        let duration = started.elapsed().as_millis() as i64;
        let _ = store.lock().unwrap().finish_request(
            rid,
            &now_iso(),
            ok,
            &api::audit_response(&resp),
            error_code.as_deref(),
            duration,
        );
    }

    resp
}

/// Lock the executor and run a modem op, or fail with `modem_not_ready`.
fn run_modem<F>(exec: &SharedExec, f: F) -> Result<Value, ApiError>
where
    F: FnOnce(&mut ModemExecutor) -> Result<Value, ApiError>,
{
    let mut guard = exec.lock().unwrap();
    match guard.as_mut() {
        Some(ex) => f(ex),
        None => Err(ApiError::modem_not_ready()),
    }
}

/// Connectivity probe: send a fixed `AT` and report the reply. The command is not
/// client-supplied — this is a reachability test, not AT passthrough.
///
/// Works while the modem is `not_ready`, which is the point: it is how you find
/// which interface answers before committing it with `set_config`. When the modem
/// is up the existing handle is reused, since `serialport` holds an exclusive
/// flock and the device cannot be opened twice.
fn check_modem(
    store: &SharedStore,
    exec: &SharedExec,
    at_port: Option<String>,
) -> Result<Value, ApiError> {
    let port_name = match at_port {
        Some(p) => p,
        None => {
            if let Some(ex) = exec.lock().unwrap().as_mut() {
                let reply = ex.check()?;
                let port = ex.port_name().to_string();
                return Ok(json!({ "check": { "port": port, "reply": reply } }));
            }
            store
                .lock()
                .unwrap()
                .get_config()
                .map_err(ApiError::storage)?
                .at_port
                .ok_or_else(|| ApiError::new("not_configured", "no AT port configured"))?
        }
    };

    let mut port = serial::open_port(&port_name).map_err(ApiError::modem)?;
    let reply = serial::send_at_command(&mut port, "AT", serial::AT_PROBE_TIMEOUT_MS)
        .map_err(ApiError::modem)?;
    Ok(json!({ "check": { "port": port_name, "reply": reply.trim() } }))
}

/// Configuration as exposed to clients — the PIN is never returned, only whether
/// one is set. Takes an already-locked `Store` so callers control the lock.
fn config_json(s: &Store) -> Result<Value, ApiError> {
    let cfg = s.get_config().map_err(ApiError::storage)?;
    Ok(json!({
        "config": {
            "at_port": cfg.at_port,
            "pin_set": cfg.pin.is_some(),
        }
    }))
}

/// Liveness only: is the modem ready. Diagnostic detail lives in `list_errors`.
fn health_value(status: &SharedStatus) -> Value {
    let st = status.lock().unwrap();
    json!({
        "status": {
            "modem": st.modem,
            "sim": st.sim,
            "started_at": st.started_at,
            "uptime_s": st.start.elapsed().as_secs(),
        }
    })
}

/// Record a request that failed to parse (before dispatch) as one audited row.
fn record_parse_failure(
    store: &SharedStore,
    ts_received: &str,
    peer: &str,
    id: Option<i64>,
    params_json: &str,
    e: &ApiError,
    started: Instant,
) {
    let Ok(s) = store.lock() else { return };
    if let Ok(rid) = s.insert_request(ts_received, peer, id, "invalid", params_json, None) {
        let duration = started.elapsed().as_millis() as i64;
        let resp = api::error_json(id, e).to_string();
        let _ = s.finish_request(rid, &now_iso(), false, &resp, Some(&e.code), duration);
        let _ = s.record_error(&now_iso(), "warn", "invalid", &e.message, Some(rid));
    }
}

fn parse_role(role: &str) -> Result<Role, ApiError> {
    Role::parse(role).ok_or_else(|| ApiError::bad_request("role must be admin or reader"))
}

fn is_last_admin(s: &Store, email: &str) -> Result<bool, ApiError> {
    let user = s.user_by_email(email).map_err(ApiError::storage)?;
    let count = s.admin_count().map_err(ApiError::storage)?;
    Ok(user.is_some_and(|u| u.role == Role::Admin) && count <= 1)
}

/// Create a session for `user` and return its token, which exists only here and
/// in the response: the database keeps its hash.
fn issue_token(s: &Store, user: &store::User, label: &str, days: i64) -> Result<(String, String), ApiError> {
    let token = auth::new_token().map_err(ApiError::storage)?;
    let expires = store::utc_in_days(days);
    s.create_session(&auth::token_hash(&token), user.id, label, &expires)
        .map_err(ApiError::storage)?;
    Ok((token, expires))
}

fn provider_error(message: String) -> ApiError {
    ApiError::new("provider_error", message)
}

fn login_start(ctx: &Ctx, conn: &mut Conn, name: &str) -> Result<Value, ApiError> {
    let provider = ctx
        .providers
        .iter()
        .find(|p| p.name == name)
        .cloned()
        .ok_or_else(|| ApiError::new("not_configured", format!("sign-in with {name} is not configured")))?;
    let code = provider.start().map_err(provider_error)?;
    let now = Instant::now();
    let interval = Duration::from_secs(code.interval);
    conn.pending = Some(PendingLogin {
        provider,
        device_code: code.device_code,
        expires: now + Duration::from_secs(code.expires_in),
        interval,
        next_poll: now + interval,
    });
    Ok(json!({
        "login": {
            "verification_url": code.verification_url,
            "user_code": code.user_code,
            "expires_in": code.expires_in,
            "interval": code.interval,
        }
    }))
}

/// One step of the device flow. Polls the provider at most at the interval it
/// asked for; a faster client just hears `pending` again.
fn login_poll(ctx: &Ctx, conn: &mut Conn) -> Result<Value, ApiError> {
    let mut p = conn.pending.take().ok_or_else(|| {
        ApiError::bad_request("no sign-in in progress on this connection; call login_start")
    })?;
    let expired = || ApiError::new("login_expired", "the sign-in code expired; start again");
    let now = Instant::now();
    if now >= p.expires {
        return Err(expired());
    }
    let pending = |p: &PendingLogin| json!({ "login": { "status": "pending", "interval": p.interval.as_secs() } });
    if now < p.next_poll {
        let resp = pending(&p);
        conn.pending = Some(p);
        return Ok(resp);
    }
    let outcome = match p.provider.poll(&p.device_code) {
        Ok(outcome) => outcome,
        Err(e) => {
            conn.pending = Some(p);
            return Err(provider_error(e));
        }
    };
    match outcome {
        auth::Poll::Pending { slow_down } => {
            if slow_down {
                p.interval += Duration::from_secs(5);
            }
            p.next_poll = Instant::now() + p.interval;
            let resp = pending(&p);
            conn.pending = Some(p);
            Ok(resp)
        }
        auth::Poll::Denied => Err(ApiError::forbidden("sign-in was declined")),
        auth::Poll::Expired => Err(expired()),
        auth::Poll::Done(identity) => {
            let s = ctx.store.lock().unwrap();
            let user = auth::authorize(&s, &identity, &ctx.admin_emails).map_err(ApiError::forbidden)?;
            let label = format!("{} sign-in", p.provider.name);
            let (token, expires) = issue_token(&s, &user, &label, auth::USER_SESSION_DAYS)?;
            Ok(json!({
                "login": { "status": "done" },
                "token": token,
                "expires": expires,
                "user": { "email": user.email, "role": user.role.as_str() },
            }))
        }
    }
}

/// `voiceapi issue-token <email> <admin|reader> <label> [days]`: on the host,
/// create the user if needed and print a token for it. The way in before any
/// provider is configured, and for agents.
fn issue_token_cli(db_path: &str, args: &[String]) -> i32 {
    let usage = "usage: voiceapi issue-token <email> <admin|reader> <label> [days]";
    let (Some(email), Some(role), Some(label)) = (args.first(), args.get(1), args.get(2)) else {
        eprintln!("{usage}");
        return 2;
    };
    let Some(role) = Role::parse(role) else {
        eprintln!("{usage}");
        return 2;
    };
    let days = match args.get(3).map(|d| d.parse::<u32>()) {
        None => auth::DEFAULT_TOKEN_DAYS,
        Some(Ok(d)) => d.clamp(1, auth::MAX_TOKEN_DAYS),
        Some(Err(_)) => {
            eprintln!("{usage}");
            return 2;
        }
    };
    let result = Store::open(db_path).and_then(|s| {
        let user = match s.user_by_email(email)? {
            Some(user) => user,
            None => s.add_user(email, role)?,
        };
        issue_token(&s, &user, label, i64::from(days)).map_err(|e| e.message)
    });
    match result {
        Ok((token, expires)) => {
            println!("{token}");
            eprintln!("expires {expires}");
            0
        }
        Err(e) => {
            eprintln!("error: {e}");
            1
        }
    }
}
