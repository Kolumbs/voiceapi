//! SQLite persistence — the single source of truth for all requests and errors.
//! Uses the bundled SQLite (no system libsqlite3 dependency).

use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;
use std::os::unix::fs::PermissionsExt;

use crate::auth::Role;

/// One row of the error log, shaped exactly like the `errors` table so the API
/// view and the database read identically.
#[derive(Serialize)]
pub struct ErrorRow {
    pub rowid: i64,
    pub ts: String,
    pub severity: String,
    pub context: Option<String>,
    pub message: String,
    pub req_rowid: Option<i64>,
}

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS requests (
  rowid         INTEGER PRIMARY KEY,
  ts_received   TEXT NOT NULL,
  ts_responded  TEXT,
  client_addr   TEXT,
  req_id        INTEGER,
  op            TEXT NOT NULL,
  params_json   TEXT,
  ok            INTEGER,
  response_json TEXT,
  error_code    TEXT,
  duration_ms   INTEGER
);
CREATE TABLE IF NOT EXISTS errors (
  rowid     INTEGER PRIMARY KEY,
  ts        TEXT NOT NULL,
  severity  TEXT NOT NULL,
  context   TEXT,
  message   TEXT NOT NULL,
  req_rowid INTEGER REFERENCES requests(rowid)
);
CREATE TABLE IF NOT EXISTS config (
  id      INTEGER PRIMARY KEY CHECK (id = 1),
  at_port TEXT,
  pin     TEXT
);
CREATE TABLE IF NOT EXISTS users (
  id      INTEGER PRIMARY KEY,
  email   TEXT NOT NULL UNIQUE,
  role    TEXT NOT NULL,
  created TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS identities (
  issuer  TEXT NOT NULL,
  subject TEXT NOT NULL,
  user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
  created TEXT NOT NULL,
  PRIMARY KEY (issuer, subject)
);
CREATE TABLE IF NOT EXISTS sessions (
  token_hash TEXT PRIMARY KEY,
  user_id    INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
  label      TEXT NOT NULL,
  created    TEXT NOT NULL,
  expires    TEXT NOT NULL
);
";

/// A local user. Timestamps in the user tables are UTC RFC 3339 with whole
/// seconds, so they compare correctly as text.
pub struct User {
    pub id: i64,
    pub email: String,
    pub role: Role,
}

/// The session a request authenticates with.
pub struct Session {
    pub user: User,
    pub token_hash: String,
    pub label: String,
    pub expires: String,
}

#[derive(Serialize)]
pub struct UserRow {
    pub email: String,
    pub role: String,
    pub created: String,
    pub providers: Vec<String>,
    pub sessions: i64,
}

pub fn utc_now() -> String {
    utc_in_days(0)
}

pub fn utc_in_days(days: i64) -> String {
    (chrono::Utc::now() + chrono::Duration::days(days))
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

fn user_from_row(r: &rusqlite::Row) -> rusqlite::Result<User> {
    let role: String = r.get(2)?;
    Ok(User {
        id: r.get(0)?,
        email: r.get(1)?,
        role: Role::parse(&role).unwrap_or(Role::Reader),
    })
}

/// Modem configuration, persisted so the service comes up unattended.
#[derive(Default)]
pub struct ModemConfig {
    pub at_port: Option<String>,
    pub pin: Option<String>,
}

pub struct Store {
    conn: Connection,
}

impl Store {
    /// Open (creating if needed) the database and apply migrations. The file is
    /// restricted to 0600 because it stores the SIM PIN.
    pub fn open(path: &str) -> Result<Self, String> {
        let store = Self::init(Connection::open(path).map_err(|e| e.to_string())?)?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .map_err(|e| format!("cannot restrict permissions on {path}: {e}"))?;
        Ok(store)
    }

    #[cfg(test)]
    pub fn open_in_memory() -> Result<Self, String> {
        Self::init(Connection::open_in_memory().map_err(|e| e.to_string())?)
    }

    fn init(conn: Connection) -> Result<Self, String> {
        conn.execute_batch("PRAGMA foreign_keys = ON;").map_err(|e| e.to_string())?;
        conn.execute_batch(SCHEMA).map_err(|e| e.to_string())?;
        let has_user_column = conn
            .prepare("SELECT 1 FROM pragma_table_info('requests') WHERE name = 'user_email'")
            .and_then(|mut st| st.exists([]))
            .map_err(|e| e.to_string())?;
        if !has_user_column {
            conn.execute_batch("ALTER TABLE requests ADD COLUMN user_email TEXT;")
                .map_err(|e| e.to_string())?;
        }
        Ok(Self { conn })
    }

    // --- users, identities, sessions -----------------------------------------

    pub fn user_by_identity(&self, issuer: &str, subject: &str) -> Result<Option<User>, String> {
        self.conn
            .query_row(
                "SELECT u.id, u.email, u.role FROM identities i JOIN users u ON u.id = i.user_id
                 WHERE i.issuer = ?1 AND i.subject = ?2",
                params![issuer, subject],
                user_from_row,
            )
            .optional()
            .map_err(|e| e.to_string())
    }

    pub fn user_by_email(&self, email: &str) -> Result<Option<User>, String> {
        self.conn
            .query_row(
                "SELECT id, email, role FROM users WHERE email = ?1",
                params![email.to_lowercase()],
                user_from_row,
            )
            .optional()
            .map_err(|e| e.to_string())
    }

    pub fn user_has_identity(&self, user_id: i64, issuer: &str) -> Result<bool, String> {
        self.conn
            .prepare("SELECT 1 FROM identities WHERE user_id = ?1 AND issuer = ?2")
            .and_then(|mut st| st.exists(params![user_id, issuer]))
            .map_err(|e| e.to_string())
    }

    pub fn bind_identity(&self, user_id: i64, issuer: &str, subject: &str) -> Result<(), String> {
        self.conn
            .execute(
                "INSERT INTO identities (issuer, subject, user_id, created) VALUES (?1, ?2, ?3, ?4)",
                params![issuer, subject, user_id, utc_now()],
            )
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    pub fn add_user(&self, email: &str, role: Role) -> Result<User, String> {
        let email = email.trim().to_lowercase();
        if self.user_by_email(&email)?.is_some() {
            return Err(format!("{email} is already a user"));
        }
        self.conn
            .execute(
                "INSERT INTO users (email, role, created) VALUES (?1, ?2, ?3)",
                params![email, role.as_str(), utc_now()],
            )
            .map_err(|e| e.to_string())?;
        Ok(User { id: self.conn.last_insert_rowid(), email, role })
    }

    pub fn set_role(&self, email: &str, role: Role) -> Result<(), String> {
        let n = self
            .conn
            .execute(
                "UPDATE users SET role = ?2 WHERE email = ?1",
                params![email.to_lowercase(), role.as_str()],
            )
            .map_err(|e| e.to_string())?;
        if n == 0 {
            return Err(format!("{email} is not a user"));
        }
        Ok(())
    }

    /// Remove a user with their identities and sessions.
    pub fn remove_user(&self, email: &str) -> Result<(), String> {
        let n = self
            .conn
            .execute("DELETE FROM users WHERE email = ?1", params![email.to_lowercase()])
            .map_err(|e| e.to_string())?;
        if n == 0 {
            return Err(format!("{email} is not a user"));
        }
        Ok(())
    }

    pub fn admin_count(&self) -> Result<i64, String> {
        self.conn
            .query_row("SELECT COUNT(*) FROM users WHERE role = 'admin'", [], |r| r.get(0))
            .map_err(|e| e.to_string())
    }

    pub fn list_users(&self) -> Result<Vec<UserRow>, String> {
        let mut st = self
            .conn
            .prepare(
                "SELECT u.email, u.role, u.created,
                   (SELECT group_concat(issuer, ' ') FROM identities WHERE user_id = u.id),
                   (SELECT COUNT(*) FROM sessions WHERE user_id = u.id AND expires > ?1)
                 FROM users u ORDER BY u.email",
            )
            .map_err(|e| e.to_string())?;
        let rows = st
            .query_map(params![utc_now()], |r| {
                let providers: Option<String> = r.get(3)?;
                Ok(UserRow {
                    email: r.get(0)?,
                    role: r.get(1)?,
                    created: r.get(2)?,
                    providers: providers
                        .map(|p| p.split(' ').map(str::to_string).collect())
                        .unwrap_or_default(),
                    sessions: r.get(4)?,
                })
            })
            .map_err(|e| e.to_string())?;
        rows.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())
    }

    pub fn create_session(
        &self,
        token_hash: &str,
        user_id: i64,
        label: &str,
        expires: &str,
    ) -> Result<(), String> {
        self.conn
            .execute(
                "INSERT INTO sessions (token_hash, user_id, label, created, expires)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![token_hash, user_id, label, utc_now(), expires],
            )
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    /// The live session for a token hash, if any; expired ones are pruned.
    pub fn session(&self, token_hash: &str) -> Result<Option<Session>, String> {
        let now = utc_now();
        self.conn
            .execute("DELETE FROM sessions WHERE expires <= ?1", params![now])
            .map_err(|e| e.to_string())?;
        self.conn
            .query_row(
                "SELECT u.id, u.email, u.role, s.label, s.expires
                 FROM sessions s JOIN users u ON u.id = s.user_id WHERE s.token_hash = ?1",
                params![token_hash],
                |r| {
                    Ok(Session {
                        user: user_from_row(r)?,
                        token_hash: token_hash.to_string(),
                        label: r.get(3)?,
                        expires: r.get(4)?,
                    })
                },
            )
            .optional()
            .map_err(|e| e.to_string())
    }

    pub fn delete_session(&self, token_hash: &str) -> Result<(), String> {
        self.conn
            .execute("DELETE FROM sessions WHERE token_hash = ?1", params![token_hash])
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    /// Current modem configuration (empty if never set).
    pub fn get_config(&self) -> Result<ModemConfig, String> {
        self.conn
            .query_row(
                "SELECT at_port, pin FROM config WHERE id = 1",
                [],
                |r| Ok(ModemConfig { at_port: r.get(0)?, pin: r.get(1)? }),
            )
            .or_else(|e| match e {
                rusqlite::Error::QueryReturnedNoRows => Ok(ModemConfig::default()),
                other => Err(other.to_string()),
            })
    }

    /// Update configuration. `None` leaves a field unchanged; `Some("")` clears it.
    pub fn set_config(&self, at_port: Option<&str>, pin: Option<&str>) -> Result<(), String> {
        // Outer Option = "was this field supplied"; inner = the value, where an
        // empty string means "clear it".
        fn norm(v: Option<&str>) -> Option<Option<&str>> {
            v.map(|s| if s.is_empty() { None } else { Some(s) })
        }
        let (at_port, pin) = (norm(at_port), norm(pin));
        self.conn
            .execute(
                "INSERT INTO config (id, at_port, pin) VALUES (1, ?1, ?2)
                 ON CONFLICT(id) DO UPDATE SET
                   at_port = CASE WHEN ?3 THEN ?1 ELSE at_port END,
                   pin     = CASE WHEN ?4 THEN ?2 ELSE pin     END",
                params![
                    at_port.flatten(),
                    pin.flatten(),
                    at_port.is_some(),
                    pin.is_some()
                ],
            )
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Record an incoming request; returns its rowid for later completion.
    pub fn insert_request(
        &self,
        ts_received: &str,
        client_addr: &str,
        req_id: Option<i64>,
        op: &str,
        params_json: &str,
        user_email: Option<&str>,
    ) -> Result<i64, String> {
        self.conn
            .execute(
                "INSERT INTO requests (ts_received, client_addr, req_id, op, params_json, user_email)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![ts_received, client_addr, req_id, op, params_json, user_email],
            )
            .map_err(|e| e.to_string())?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Complete a previously inserted request with its outcome.
    pub fn finish_request(
        &self,
        rowid: i64,
        ts_responded: &str,
        ok: bool,
        response_json: &str,
        error_code: Option<&str>,
        duration_ms: i64,
    ) -> Result<(), String> {
        self.conn
            .execute(
                "UPDATE requests
                 SET ts_responded = ?2, ok = ?3, response_json = ?4, error_code = ?5, duration_ms = ?6
                 WHERE rowid = ?1",
                params![rowid, ts_responded, ok as i64, response_json, error_code, duration_ms],
            )
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Record an error not necessarily tied to a request (e.g. bring-up).
    pub fn record_error(
        &self,
        ts: &str,
        severity: &str,
        context: &str,
        message: &str,
        req_rowid: Option<i64>,
    ) -> Result<(), String> {
        self.conn
            .execute(
                "INSERT INTO errors (ts, severity, context, message, req_rowid)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![ts, severity, context, message, req_rowid],
            )
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Most recent errors, newest first.
    pub fn recent_errors(&self, limit: u32) -> Result<Vec<ErrorRow>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT rowid, ts, severity, context, message, req_rowid
                 FROM errors ORDER BY rowid DESC LIMIT ?1",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(params![limit], |r| {
                Ok(ErrorRow {
                    rowid: r.get(0)?,
                    ts: r.get(1)?,
                    severity: r.get(2)?,
                    context: r.get(3)?,
                    message: r.get(4)?,
                    req_rowid: r.get(5)?,
                })
            })
            .map_err(|e| e.to_string())?;
        rows.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sessions_live_until_they_expire_or_are_deleted() {
        let store = Store::open_in_memory().unwrap();
        let user = store.add_user("A@Example.com", Role::Reader).unwrap();
        assert_eq!(user.email, "a@example.com");
        store.create_session("live", user.id, "cli", &utc_in_days(30)).unwrap();
        store.create_session("old", user.id, "cli", &utc_in_days(-1)).unwrap();

        let s = store.session("live").unwrap().expect("a live session");
        assert_eq!(s.user.email, "a@example.com");
        assert_eq!(s.label, "cli");
        assert!(store.session("old").unwrap().is_none());
        assert!(store.session("unknown").unwrap().is_none());

        store.delete_session("live").unwrap();
        assert!(store.session("live").unwrap().is_none());
    }

    #[test]
    fn removing_a_user_removes_their_identities_and_sessions() {
        let store = Store::open_in_memory().unwrap();
        let user = store.add_user("a@example.com", Role::Admin).unwrap();
        store.bind_identity(user.id, "iss", "sub").unwrap();
        store.create_session("t", user.id, "cli", &utc_in_days(1)).unwrap();
        assert_eq!(store.list_users().unwrap()[0].providers, vec!["iss"]);

        store.remove_user("a@example.com").unwrap();
        assert!(store.user_by_identity("iss", "sub").unwrap().is_none());
        assert!(store.session("t").unwrap().is_none());
        assert!(store.remove_user("a@example.com").is_err());
    }

    #[test]
    fn roles_change_and_admins_are_counted() {
        let store = Store::open_in_memory().unwrap();
        store.add_user("a@example.com", Role::Admin).unwrap();
        store.add_user("b@example.com", Role::Reader).unwrap();
        assert!(store.add_user("b@example.com", Role::Reader).is_err());
        assert_eq!(store.admin_count().unwrap(), 1);
        store.set_role("b@example.com", Role::Admin).unwrap();
        assert_eq!(store.admin_count().unwrap(), 2);
        assert!(store.set_role("nobody@example.com", Role::Admin).is_err());
    }
}
