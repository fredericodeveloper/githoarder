//! SQLite persistence: users, sessions and tracked repositories.

use rusqlite::{Connection, params};
use std::time::{SystemTime, UNIX_EPOCH};

pub fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[derive(Debug, Clone)]
pub struct User {
    pub id: i64,
    pub username: String,
    pub password_hash: String,
    pub is_admin: bool,
    pub created_at: i64,
}

#[allow(dead_code)] // mirrors the repos table
#[derive(Debug, Clone)]
pub struct Repo {
    pub id: i64,
    pub owner_id: i64,
    pub url: String,
    pub name: String,
    pub path: String,
    pub branch: String,
    pub interval_secs: i64,
    pub last_remote_oid: String,
    pub last_sync_at: Option<i64>,
    pub last_status: String,
    pub last_error: String,
    pub last_backup: String,
    pub enabled: bool,
    pub created_at: i64,
    pub credential_id: Option<i64>,
    /// "all" mirrors every branch, "specific" one chosen branch, "default"
    /// only the repo's default branch.
    pub branch_scope: String,
    /// The branch tracked when `branch_scope` is "specific" (empty otherwise).
    pub branch_name: String,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct Backup {
    pub id: i64,
    pub repo_id: i64,
    pub filename: String,
    pub path: String,
    pub size: i64,
    pub created_at: i64,
}

const SCHEMA: &str = r#"
PRAGMA journal_mode = WAL;
PRAGMA foreign_keys = ON;

CREATE TABLE IF NOT EXISTS users (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    username      TEXT    NOT NULL UNIQUE,
    password_hash TEXT    NOT NULL,
    is_admin      INTEGER NOT NULL DEFAULT 0,
    created_at    INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS sessions (
    token      TEXT    PRIMARY KEY,
    user_id    INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    expires_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_sessions_user ON sessions(user_id);
CREATE INDEX IF NOT EXISTS idx_sessions_expiry ON sessions(expires_at);

CREATE TABLE IF NOT EXISTS repos (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    owner_id        INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    url             TEXT    NOT NULL,
    name            TEXT    NOT NULL,
    path            TEXT    NOT NULL,
    branch          TEXT    NOT NULL DEFAULT '',
    interval_secs   INTEGER NOT NULL DEFAULT 3600,
    last_remote_oid TEXT    NOT NULL DEFAULT '',
    last_sync_at    INTEGER,
    last_status     TEXT    NOT NULL DEFAULT 'pending',
    last_error      TEXT    NOT NULL DEFAULT '',
    last_backup     TEXT    NOT NULL DEFAULT '',
    enabled         INTEGER NOT NULL DEFAULT 1,
    created_at      INTEGER NOT NULL,
    branch_scope    TEXT    NOT NULL DEFAULT 'all',
    branch_name     TEXT    NOT NULL DEFAULT '',
    UNIQUE(owner_id, url)
);
CREATE INDEX IF NOT EXISTS idx_repos_owner ON repos(owner_id);

CREATE TABLE IF NOT EXISTS backups (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    repo_id    INTEGER NOT NULL REFERENCES repos(id) ON DELETE CASCADE,
    filename   TEXT    NOT NULL,
    path       TEXT    NOT NULL,
    size       INTEGER NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_backups_repo ON backups(repo_id);
CREATE INDEX IF NOT EXISTS idx_backups_created ON backups(created_at);

CREATE TABLE IF NOT EXISTS credentials (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    user_id    INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    name       TEXT    NOT NULL,
    username   TEXT    NOT NULL,
    secret     TEXT    NOT NULL,
    updated_at INTEGER NOT NULL,
    UNIQUE(user_id, name)
);
"#;

pub fn init(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(SCHEMA)?;
    // Migrate databases created before credentials gained a display name.
    let has_name = conn
        .prepare("SELECT 1 FROM pragma_table_info('credentials') WHERE name = 'name'")?
        .exists([])?;
    if !has_name {
        conn.execute(
            "ALTER TABLE credentials ADD COLUMN name TEXT NOT NULL DEFAULT ''",
            [],
        )?;
    }
    // Migrate the single per-user credential row into the multi-credential schema.
    let has_id = conn
        .prepare("SELECT 1 FROM pragma_table_info('credentials') WHERE name = 'id'")?
        .exists([])?;
    if !has_id {
        conn.execute_batch(
            "CREATE TABLE credentials__new (
                id         INTEGER PRIMARY KEY AUTOINCREMENT,
                user_id    INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
                name       TEXT    NOT NULL,
                username   TEXT    NOT NULL,
                secret     TEXT    NOT NULL,
                updated_at INTEGER NOT NULL,
                UNIQUE(user_id, name)
             );
             INSERT INTO credentials__new (user_id, name, username, secret, updated_at)
                 SELECT user_id, name, username, secret, updated_at FROM credentials;
             DROP TABLE credentials;
             ALTER TABLE credentials__new RENAME TO credentials;",
        )?;
    }
    // Repos gain a branch scope; existing repos keep mirroring everything.
    let has_scope_col = conn
        .prepare("SELECT 1 FROM pragma_table_info('repos') WHERE name = 'branch_scope'")?
        .exists([])?;
    if !has_scope_col {
        conn.execute(
            "ALTER TABLE repos ADD COLUMN branch_scope TEXT NOT NULL DEFAULT 'all'",
            [],
        )?;
    }
    // The branch picked when the scope is "specific" (empty otherwise).
    let has_branch_name_col = conn
        .prepare("SELECT 1 FROM pragma_table_info('repos') WHERE name = 'branch_name'")?
        .exists([])?;
    if !has_branch_name_col {
        conn.execute(
            "ALTER TABLE repos ADD COLUMN branch_name TEXT NOT NULL DEFAULT ''",
            [],
        )?;
    }
    // Repos gain an optional credential; existing rows keep their owner's.
    let has_cred_col = conn
        .prepare("SELECT 1 FROM pragma_table_info('repos') WHERE name = 'credential_id'")?
        .exists([])?;
    if !has_cred_col {
        conn.execute(
            "ALTER TABLE repos ADD COLUMN credential_id INTEGER REFERENCES credentials(id) ON DELETE SET NULL",
            [],
        )?;
        conn.execute(
            "UPDATE repos SET credential_id = (SELECT id FROM credentials WHERE credentials.user_id = repos.owner_id LIMIT 1) WHERE credential_id IS NULL",
            [],
        )?;
    }
    Ok(())
}

// ---------------------------------------------------------------- users

pub fn user_count(conn: &Connection) -> i64 {
    conn.query_row("SELECT COUNT(*) FROM users", [], |r| r.get(0))
        .unwrap_or(0)
}

pub fn create_user(
    conn: &Connection,
    username: &str,
    password_hash: &str,
    is_admin: bool,
) -> rusqlite::Result<User> {
    let now = now_secs();
    conn.execute(
        "INSERT INTO users (username, password_hash, is_admin, created_at) VALUES (?1, ?2, ?3, ?4)",
        params![username, password_hash, is_admin, now],
    )?;
    let id = conn.last_insert_rowid();
    get_user_by_id(conn, id)
        .ok_or(rusqlite::Error::QueryReturnedNoRows)
}

pub fn get_user_by_id(conn: &Connection, id: i64) -> Option<User> {
    conn.query_row(
        "SELECT id, username, password_hash, is_admin, created_at FROM users WHERE id = ?1",
        params![id],
        user_from_row,
    )
    .ok()
}

pub fn get_user_by_username(conn: &Connection, username: &str) -> Option<User> {
    conn.query_row(
        "SELECT id, username, password_hash, is_admin, created_at FROM users WHERE username = ?1",
        params![username],
        user_from_row,
    )
    .ok()
}

pub fn list_users(conn: &Connection) -> Vec<User> {
    let mut stmt = conn
        .prepare("SELECT id, username, password_hash, is_admin, created_at FROM users ORDER BY id")
        .expect("prepare users");
    stmt.query_map([], user_from_row)
        .expect("query users")
        .filter_map(Result::ok)
        .collect()
}

fn user_from_row(row: &rusqlite::Row) -> rusqlite::Result<User> {
    Ok(User {
        id: row.get(0)?,
        username: row.get(1)?,
        password_hash: row.get(2)?,
        is_admin: row.get(3)?,
        created_at: row.get(4)?,
    })
}

pub fn update_user_password(conn: &Connection, user_id: i64, hash: &str) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE users SET password_hash = ?1 WHERE id = ?2",
        params![hash, user_id],
    )?;
    Ok(())
}

pub fn admin_count(conn: &Connection) -> i64 {
    conn.query_row("SELECT COUNT(*) FROM users WHERE is_admin = 1", [], |r| r.get(0))
        .unwrap_or(0)
}

/// Delete a user. Sessions and repos (with their backup rows) cascade; the
/// caller is responsible for removing clone and bundle files from disk.
pub fn delete_user(conn: &Connection, user_id: i64) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM users WHERE id = ?1", params![user_id])?;
    Ok(())
}

#[derive(Debug, Clone)]
pub struct Credentials {
    pub id: i64,
    pub name: String,
    pub username: String,
    pub secret: String,
    pub updated_at: i64,
}

/// All named git credentials of a user, ordered by name.
pub fn list_credentials(conn: &Connection, user_id: i64) -> Vec<Credentials> {
    let mut stmt = conn
        .prepare(
            "SELECT id, name, username, secret, updated_at FROM credentials
             WHERE user_id = ?1 ORDER BY name COLLATE NOCASE",
        )
        .expect("valid credentials query");
    stmt.query_map(params![user_id], |row| {
        Ok(Credentials {
            id: row.get(0)?,
            name: row.get(1)?,
            username: row.get(2)?,
            secret: row.get(3)?,
            updated_at: row.get(4)?,
        })
    })
    .expect("valid credentials query")
    .filter_map(Result::ok)
    .collect()
}

/// Fetch one credential, scoped to its owner (used by the scanner).
pub fn get_credential_for_user(
    conn: &Connection,
    id: i64,
    user_id: i64,
) -> Option<Credentials> {
    conn.query_row(
        "SELECT id, name, username, secret, updated_at FROM credentials WHERE id = ?1 AND user_id = ?2",
        params![id, user_id],
        |row| {
            Ok(Credentials {
                id: row.get(0)?,
                name: row.get(1)?,
                username: row.get(2)?,
                secret: row.get(3)?,
                updated_at: row.get(4)?,
            })
        },
    )
    .ok()
}

/// True when another credential of this user already carries the name.
pub fn credential_name_exists(
    conn: &Connection,
    user_id: i64,
    name: &str,
    exclude_id: Option<i64>,
) -> bool {
    match exclude_id {
        Some(id) => conn
            .query_row(
                "SELECT 1 FROM credentials WHERE user_id = ?1 AND name = ?2 AND id <> ?3",
                params![user_id, name, id],
                |_| Ok(true),
            )
            .unwrap_or(false),
        None => conn
            .query_row(
                "SELECT 1 FROM credentials WHERE user_id = ?1 AND name = ?2",
                params![user_id, name],
                |_| Ok(true),
            )
            .unwrap_or(false),
    }
}

/// Insert a new credential, or update the given one when `id` is set.
pub fn upsert_credential(
    conn: &Connection,
    user_id: i64,
    id: Option<i64>,
    name: &str,
    username: &str,
    secret: &str,
) -> rusqlite::Result<()> {
    match id {
        Some(id) => conn.execute(
            "UPDATE credentials SET name = ?1, username = ?2, secret = ?3, updated_at = ?4
             WHERE id = ?5 AND user_id = ?6",
            params![name, username, secret, now_secs(), id, user_id],
        )?,
        None => conn.execute(
            "INSERT INTO credentials (user_id, name, username, secret, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![user_id, name, username, secret, now_secs()],
        )?,
    };
    Ok(())
}

pub fn delete_credentials(conn: &Connection, user_id: i64, id: i64) -> rusqlite::Result<()> {
    conn.execute(
        "DELETE FROM credentials WHERE id = ?1 AND user_id = ?2",
        params![id, user_id],
    )?;
    Ok(())
}

// ------------------------------------------------------------- sessions

pub fn create_session(conn: &Connection, user_id: i64, ttl_secs: i64) -> rusqlite::Result<String> {
    let token = uuid::Uuid::new_v4().to_string();
    let expires = now_secs() + ttl_secs;
    conn.execute(
        "INSERT INTO sessions (token, user_id, expires_at) VALUES (?1, ?2, ?3)",
        params![token, user_id, expires],
    )?;
    Ok(token)
}

/// Resolve a session token to its user, honouring expiry.
pub fn user_for_session(conn: &Connection, token: &str) -> Option<User> {
    let now = now_secs();
    conn.query_row(
        "SELECT u.id, u.username, u.password_hash, u.is_admin, u.created_at
         FROM sessions s JOIN users u ON u.id = s.user_id
         WHERE s.token = ?1 AND s.expires_at > ?2",
        params![token, now],
        user_from_row,
    )
    .ok()
}

pub fn delete_session(conn: &Connection, token: &str) {
    let _ = conn.execute("DELETE FROM sessions WHERE token = ?1", params![token]);
}

pub fn cleanup_sessions(conn: &Connection) {
    let now = now_secs();
    let _ = conn.execute("DELETE FROM sessions WHERE expires_at <= ?1", params![now]);
}

// ---------------------------------------------------------------- repos

const REPO_COLS: &str = "id, owner_id, url, name, path, branch, interval_secs, last_remote_oid, \
                         last_sync_at, last_status, last_error, last_backup, enabled, created_at, \
                         credential_id, branch_scope, branch_name";

fn repo_from_row(row: &rusqlite::Row) -> rusqlite::Result<Repo> {
    Ok(Repo {
        id: row.get(0)?,
        owner_id: row.get(1)?,
        url: row.get(2)?,
        name: row.get(3)?,
        path: row.get(4)?,
        branch: row.get(5)?,
        interval_secs: row.get(6)?,
        last_remote_oid: row.get(7)?,
        last_sync_at: row.get(8)?,
        last_status: row.get(9)?,
        last_error: row.get(10)?,
        last_backup: row.get(11)?,
        enabled: row.get(12)?,
        created_at: row.get(13)?,
        credential_id: row.get(14)?,
        branch_scope: row.get(15)?,
        branch_name: row.get(16)?,
    })
}

pub fn add_repo(
    conn: &Connection,
    owner_id: i64,
    url: &str,
    name: &str,
    repos_dir: &std::path::Path,
    interval_secs: i64,
    credential_id: Option<i64>,
    branch_scope: &str,
) -> rusqlite::Result<Repo> {
    let now = now_secs();
    conn.execute(
        "INSERT INTO repos (owner_id, url, name, path, interval_secs, created_at, credential_id, branch_scope)
         VALUES (?1, ?2, ?3, '', ?4, ?5, ?6, ?7)",
        params![owner_id, url, name, interval_secs, now, credential_id, branch_scope],
    )?;
    let id = conn.last_insert_rowid();
    let path = repos_dir.join(id.to_string());
    conn.execute(
        "UPDATE repos SET path = ?1 WHERE id = ?2",
        params![path.to_string_lossy().to_string(), id],
    )?;
    get_repo(conn, id).ok_or(rusqlite::Error::QueryReturnedNoRows)
}

pub fn get_repo(conn: &Connection, id: i64) -> Option<Repo> {
    let sql = format!("SELECT {REPO_COLS} FROM repos WHERE id = ?1");
    conn.query_row(&sql, params![id], repo_from_row).ok()
}

pub fn get_repo_for_user(conn: &Connection, id: i64, user_id: i64) -> Option<Repo> {
    let sql = format!("SELECT {REPO_COLS} FROM repos WHERE id = ?1 AND owner_id = ?2");
    conn.query_row(&sql, params![id, user_id], repo_from_row)
        .ok()
}

/// Look up an existing repo by owner + exact URL (used for duplicate checks).
pub fn find_repo_by_url(conn: &Connection, owner_id: i64, url: &str) -> Option<Repo> {
    let sql = format!("SELECT {REPO_COLS} FROM repos WHERE owner_id = ?1 AND url = ?2");
    conn.query_row(&sql, params![owner_id, url], repo_from_row)
        .ok()
}

pub fn list_repos_for_user(conn: &Connection, user_id: i64) -> Vec<Repo> {
    let sql = format!("SELECT {REPO_COLS} FROM repos WHERE owner_id = ?1 ORDER BY id DESC");
    let mut stmt = conn.prepare(&sql).expect("prepare repos");
    stmt.query_map(params![user_id], repo_from_row)
        .expect("query repos")
        .filter_map(Result::ok)
        .collect()
}

/// Atomically claim every enabled repo whose sync is due, returning them so the
/// scanner can't pick the same repo twice before the previous run finished.
pub fn repos_due_for_sync(conn: &Connection, now: i64) -> Vec<Repo> {
    let sql = format!(
        "SELECT {REPO_COLS} FROM repos
         WHERE enabled = 1 AND (last_sync_at IS NULL OR last_sync_at + interval_secs <= ?1)
         ORDER BY last_sync_at IS NOT NULL, last_sync_at ASC"
    );
    let mut repos = Vec::new();
    {
        let mut stmt = conn.prepare(&sql).expect("prepare due repos");
        let rows = stmt
            .query_map(params![now], repo_from_row)
            .expect("query due repos");
        for row in rows.flatten() {
            repos.push(row);
        }
    }
    for repo in &repos {
        let _ = conn.execute(
            "UPDATE repos SET last_sync_at = ?1 WHERE id = ?2",
            params![now, repo.id],
        );
    }
    repos
}

#[derive(Debug, Clone)]
pub struct SyncResult {
    pub status: String,
    pub error: String,
    pub branch: String,
    pub remote_oid: String,
    pub backup: String,
}

pub fn record_sync_result(conn: &Connection, repo_id: i64, result: &SyncResult) {
    let now = now_secs();
    let _ = conn.execute(
        "UPDATE repos
         SET last_status = ?1, last_error = ?2, branch = ?3,
             last_remote_oid = ?4,
             last_backup = CASE WHEN ?5 != '' THEN ?5 ELSE last_backup END,
             last_sync_at = ?6
         WHERE id = ?7",
        params![
            result.status,
            result.error,
            result.branch,
            result.remote_oid,
            result.backup,
            now,
            repo_id
        ],
    );

    // A non-empty backup path means a force-push bundle was just written.
    if !result.backup.is_empty() {
        let filename = std::path::Path::new(&result.backup)
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| result.backup.clone());
        let size = std::fs::metadata(&result.backup)
            .map(|m| m.len() as i64)
            .unwrap_or(0);
        let _ = conn.execute(
            "INSERT INTO backups (repo_id, filename, path, size, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![repo_id, filename, result.backup, size, now],
        );
    }
}

// --------------------------------------------------------------- backups

pub fn delete_repo(conn: &Connection, repo_id: i64) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM repos WHERE id = ?1", params![repo_id])?;
    Ok(())
}

/// Switch a repo's branch scope and, for "specific", the branch it tracks.
pub fn update_repo_scope(
    conn: &Connection,
    repo_id: i64,
    scope: &str,
    branch_name: &str,
) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE repos SET branch_scope = ?1, branch_name = ?2 WHERE id = ?3",
        params![scope, branch_name, repo_id],
    )?;
    Ok(())
}

/// All backup file paths belonging to a repo (used when deleting a repo).
pub fn backup_paths_for_repo(conn: &Connection, repo_id: i64) -> Vec<String> {
    let mut stmt = match conn.prepare("SELECT path FROM backups WHERE repo_id = ?1") {
        Ok(s) => s,
        Err(_) => return Vec::new(),
    };
    stmt.query_map(params![repo_id], |r| r.get::<_, String>(0))
        .map(|rows| rows.filter_map(Result::ok).collect())
        .unwrap_or_default()
}

/// Number of backups per repo id, for the dashboard badges.
pub fn backup_counts_by_repo(conn: &Connection) -> std::collections::HashMap<i64, i64> {
    let mut map = std::collections::HashMap::new();
    if let Ok(mut stmt) = conn.prepare("SELECT repo_id, COUNT(*) FROM backups GROUP BY repo_id") {
        if let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))) {
            for (repo_id, count) in rows.flatten() {
                map.insert(repo_id, count);
            }
        }
    }
    map
}

#[derive(Debug, Clone)]
pub struct BackupRow {
    pub id: i64,
    pub filename: String,
    pub size: i64,
    pub created_at: i64,
    pub exists: bool,
}

/// All backups of a single repo, newest first.
pub fn list_backups_for_repo(conn: &Connection, repo_id: i64) -> Vec<BackupRow> {
    let sql = "SELECT id, filename, size, created_at, path
               FROM backups
               WHERE repo_id = ?1
               ORDER BY created_at DESC, id DESC";
    let mut stmt = match conn.prepare(sql) {
        Ok(s) => s,
        Err(_) => return Vec::new(),
    };
    stmt.query_map(params![repo_id], |row| {
        let path: String = row.get(4)?;
        Ok(BackupRow {
            id: row.get(0)?,
            filename: row.get(1)?,
            size: row.get(2)?,
            created_at: row.get(3)?,
            exists: std::path::Path::new(&path).exists(),
        })
    })
    .map(|rows| rows.filter_map(Result::ok).collect())
    .unwrap_or_default()
}

/// Fetch a backup together with the id of the user who owns its repo.
pub fn get_backup_with_owner(conn: &Connection, backup_id: i64) -> Option<(Backup, i64)> {
    let sql = "SELECT b.id, b.repo_id, b.filename, b.path, b.size, b.created_at, r.owner_id
               FROM backups b
               JOIN repos r ON r.id = b.repo_id
               WHERE b.id = ?1";
    conn.query_row(sql, params![backup_id], |row| {
        Ok((
            Backup {
                id: row.get(0)?,
                repo_id: row.get(1)?,
                filename: row.get(2)?,
                path: row.get(3)?,
                size: row.get(4)?,
                created_at: row.get(5)?,
            },
            row.get::<_, i64>(6)?,
        ))
    })
    .ok()
}
