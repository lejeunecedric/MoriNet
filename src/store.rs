//! SQLite persistence layer (Phase 2): users, vaults, per-user ACL.
//!
//! Schema is versioned via `sqlx::migrate!("./migrations")` (REQ-OPS-004).

use std::path::Path;

use sqlx::sqlite::SqlitePoolOptions;
use sqlx::SqlitePool;

/// Minimal bcrypt cost for test fixtures only (default cost 12 is ~200ms).
#[cfg(test)]
pub const TEST_BCRYPT_COST: u32 = 4;

/// Phase 22 (T-22-03): cap on the *length* (in chars) of a recorded
/// auto-refresh error message, mirroring `MAX_MISS_PATH_CHARS` (src/okf.rs) —
/// a repeatedly failing vault cannot bloat `last_auto_refresh_error` without
/// bound. Truncation is char-safe (`chars().take`, never byte slicing).
pub const MAX_AUTO_REFRESH_ERROR_CHARS: usize = 500;

#[derive(Debug, Clone)]
pub struct Vault {
    pub id: i64,
    pub slug: String,
    pub name: String,
    pub book_path: String,
    /// `global` (shared through groups) or `personal` (solo, owner only).
    pub scope: String,
    /// Owner email for a personal vault; None for a global one.
    pub owner_email: Option<String>,
    /// Owner display option: keep mdBook chapter page numbers visible
    /// (REQ-VOPT-001; default false = hidden by the global CSS rule).
    pub keep_page_numbers: bool,
    /// Owner display option: mdBook theme name; `""` = mdBook default/auto
    /// (REQ-VOPT-002; whitelisted server-side to light|navy|rust|coal|ayu).
    pub theme: String,
}

/// Row shape shared by the vault-list queries:
/// `(id, slug, name, book_path, scope, owner_email, keep_page_numbers, theme)`.
type VaultRow = (
    i64,
    String,
    String,
    String,
    String,
    Option<String>,
    bool,
    String,
);

#[derive(Debug, Clone)]
pub struct User {
    pub id: i64,
    pub email: String,
    pub role: String,
    /// Shown in the UI. `None` until the user sets one; the email stays the
    /// login identifier.
    pub display_name: Option<String>,
}

/// An API token row for the `/account` listing — the hash is never exposed.
#[derive(Debug, Clone)]
pub struct ApiToken {
    pub id: i64,
    pub name: String,
    pub created_at: i64,
    pub last_used_at: Option<i64>,
}

/// A vault as seen by a user, with the role they hold on it.
#[derive(Debug, Clone)]
pub struct AccessibleVault {
    pub vault: Vault,
    /// 'read' or 'write'. A personal vault always yields 'write' for its owner.
    pub role: String,
    pub personal: bool,
    /// True only on share-derived rows: the vault reaches this user through a
    /// direct email share, so the web layer can render "Remove from my view".
    pub direct_share: bool,
}

/// Site-wide branding singleton (migrations 0017/0018/0019, table
/// `site_branding`).
/// The "no branding" state is the *absence of a row*, not a default row.
#[derive(Debug, Clone)]
pub struct SiteBranding {
    /// Monotonic version used to reject stale administration forms.
    pub revision: i64,
    /// Display name of the site (migration 0018): `TEXT NOT NULL DEFAULT
    /// 'MoriNet'` with a CHECK on 1..=80 trimmed chars.
    pub site_name: String,
    /// Interface language (migration 0019): `TEXT NOT NULL DEFAULT 'en'`
    /// with a CHECK restricting it to 'fr', 'en', 'es', 'de'.
    pub site_language: String,
    /// Raw logo bytes; `None` = no logo. Must be `None` together with
    /// `logo_mime` (enforced by the table CHECK).
    pub logo_data: Option<Vec<u8>>,
    pub logo_mime: Option<String>,
    /// `'left'` or `'right'` (table CHECK). Note: `Default` yields `""`,
    /// which the CHECK rejects on save — callers set a valid position.
    pub logo_position: String,
    pub background_color: Option<String>,
    pub foreground_color: Option<String>,
    pub accent_color: Option<String>,
}

impl Default for SiteBranding {
    /// `site_name` defaults to `"MoriNet"` (the migration 0018 column
    /// default) and `site_language` to `"en"` (the migration 0019 column
    /// default); other fields keep the former derived defaults.
    fn default() -> Self {
        SiteBranding {
            revision: 0,
            site_name: "MoriNet".to_string(),
            site_language: "en".to_string(),
            logo_data: None,
            logo_mime: None,
            logo_position: String::new(),
            background_color: None,
            foreground_color: None,
            accent_color: None,
        }
    }
}

/// What the user may do on a vault. Ordering matters: `None < Read < Write`,
/// so `max()` picks the strongest grant when several sources overlap.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Access {
    None,
    Read,
    Write,
}

impl Access {
    pub fn can_read(self) -> bool {
        matches!(self, Access::Read | Access::Write)
    }
    pub fn can_write(self) -> bool {
        matches!(self, Access::Write)
    }
    fn parse(role: &str) -> Access {
        match role {
            "write" => Access::Write,
            "read" => Access::Read,
            _ => Access::None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Store {
    pub pool: SqlitePool,
}

impl Store {
    /// Open (or create) the SQLite database at `db_path` and run migrations.
    pub async fn connect(db_path: &Path) -> anyhow::Result<Self> {
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let url = format!("sqlite://{}?mode=rwc", db_path.display());
        let pool = SqlitePoolOptions::new()
            .max_connections(5)
            .connect(&url)
            .await?;
        sqlx::migrate!("./migrations").run(&pool).await?;
        Ok(Self { pool })
    }

    /// In-memory store for tests.
    pub async fn connect_memory() -> anyhow::Result<Self> {
        let pool = SqlitePoolOptions::new()
            .max_connections(5)
            .connect("sqlite::memory:")
            .await?;
        sqlx::migrate!("./migrations").run(&pool).await?;
        Ok(Self { pool })
    }

    /// Idempotently create the bootstrap admin (REQ-AUTH-001, staging-grade env creds).
    pub async fn ensure_admin(&self, email: &str, password: &str) -> anyhow::Result<()> {
        let existing: Option<(i64,)> = sqlx::query_as("SELECT id FROM users WHERE email = ?")
            .bind(email)
            .fetch_optional(&self.pool)
            .await?;
        if existing.is_some() {
            return Ok(());
        }
        let hash = bcrypt::hash(password, bcrypt::DEFAULT_COST)?;
        sqlx::query("INSERT INTO users (email, password_hash, role) VALUES (?, ?, 'admin')")
            .bind(email)
            .bind(hash)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Idempotently register a vault; updates the book path if it changed.
    pub async fn seed_vault(&self, slug: &str, name: &str, book_path: &Path) -> anyhow::Result<()> {
        let path_str = book_path.display().to_string();
        let existing: Option<(String,)> =
            sqlx::query_as("SELECT book_path FROM vaults WHERE slug = ?")
                .bind(slug)
                .fetch_optional(&self.pool)
                .await?;
        match existing {
            None => {
                sqlx::query(
                    "INSERT INTO vaults (slug, name, book_path, last_refreshed_at) \
                     VALUES (?, ?, ?, datetime('now'))",
                )
                .bind(slug)
                .bind(name)
                .bind(&path_str)
                .execute(&self.pool)
                .await?;
            }
            Some((old_path,)) if old_path != path_str => {
                sqlx::query(
                    "UPDATE vaults SET name = ?, book_path = ?, last_refreshed_at = datetime('now') \
                     WHERE slug = ?",
                )
                .bind(name)
                .bind(&path_str)
                .bind(slug)
                .execute(&self.pool)
                .await?;
            }
            _ => {}
        }
        Ok(())
    }

    /// Verify credentials against the users table (bcrypt). Returns the user on success.
    pub async fn verify_login(&self, email: &str, password: &str) -> anyhow::Result<Option<User>> {
        let row: Option<(i64, String, String, String, Option<String>)> = sqlx::query_as(
            "SELECT id, email, password_hash, role, display_name FROM users WHERE email = ?",
        )
        .bind(email)
        .fetch_optional(&self.pool)
        .await?;
        match row {
            Some((id, email, hash, role, display_name)) => {
                if bcrypt::verify(password, &hash)? {
                    Ok(Some(User {
                        id,
                        email,
                        role,
                        display_name,
                    }))
                } else {
                    Ok(None)
                }
            }
            None => Ok(None),
        }
    }

    /// List vaults visible to `email`: admins see all, readers see ACL-granted ones.
    pub async fn list_vaults_for(&self, email: &str) -> anyhow::Result<Vec<Vault>> {
        let role: Option<(String,)> = sqlx::query_as("SELECT role FROM users WHERE email = ?")
            .bind(email)
            .fetch_optional(&self.pool)
            .await?;
        match role {
            None => Ok(vec![]),
            Some((r,)) if r == "admin" => self.list_all_vaults().await,
            Some(_) => {
                let rows: Vec<VaultRow> = sqlx::query_as(
                    "SELECT v.id, v.slug, v.name, v.book_path, v.scope, owner.email, \
                     v.keep_page_numbers, v.theme \
                     FROM vaults v \
                     JOIN vault_acl a ON a.vault_id = v.id \
                     JOIN users u ON u.id = a.user_id \
                     LEFT JOIN users owner ON owner.id = v.owner_id \
                     WHERE u.email = ? \
                     ORDER BY v.slug",
                )
                .bind(email)
                .fetch_all(&self.pool)
                .await?;
                Ok(rows
                    .into_iter()
                    .map(
                        |(
                            id,
                            slug,
                            name,
                            book_path,
                            scope,
                            owner_email,
                            keep_page_numbers,
                            theme,
                        )| {
                            Vault {
                                id,
                                slug,
                                name,
                                book_path,
                                scope,
                                owner_email,
                                keep_page_numbers,
                                theme,
                            }
                        },
                    )
                    .collect())
            }
        }
    }

    pub async fn list_all_vaults(&self) -> anyhow::Result<Vec<Vault>> {
        let rows: Vec<VaultRow> = sqlx::query_as(
            "SELECT v.id, v.slug, v.name, v.book_path, v.scope, u.email, \
             v.keep_page_numbers, v.theme
             FROM vaults v LEFT JOIN users u ON u.id = v.owner_id
             ORDER BY v.scope, v.slug",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(
                |(id, slug, name, book_path, scope, owner_email, keep_page_numbers, theme)| Vault {
                    id,
                    slug,
                    name,
                    book_path,
                    scope,
                    owner_email,
                    keep_page_numbers,
                    theme,
                },
            )
            .collect())
    }

    /// Whether `email` may access the vault with the given slug (REQ-VAULT-004).
    /// Admins may access any vault that exists; readers need an ACL row.
    pub async fn acl_allows(&self, email: &str, slug: &str) -> anyhow::Result<bool> {
        let row: Option<(String,)> = sqlx::query_as("SELECT u.role FROM users u WHERE u.email = ?")
            .bind(email)
            .fetch_optional(&self.pool)
            .await?;
        let role = match row {
            Some((r,)) => r,
            None => return Ok(false),
        };
        if role == "admin" {
            let exists: Option<(i64,)> = sqlx::query_as("SELECT id FROM vaults WHERE slug = ?")
                .bind(slug)
                .fetch_optional(&self.pool)
                .await?;
            return Ok(exists.is_some());
        }
        let granted: Option<(i64,)> = sqlx::query_as(
            "SELECT v.id \
             FROM vaults v \
             JOIN vault_acl a ON a.vault_id = v.id \
             JOIN users u ON u.id = a.user_id \
             WHERE u.email = ? AND v.slug = ?",
        )
        .bind(email)
        .bind(slug)
        .fetch_optional(&self.pool)
        .await?;
        Ok(granted.is_some())
    }

    /// Grant a user access to a vault (idempotent).
    pub async fn grant_acl(&self, email: &str, slug: &str) -> anyhow::Result<()> {
        sqlx::query(
            "INSERT OR IGNORE INTO vault_acl (vault_id, user_id) \
             SELECT v.id, u.id FROM vaults v, users u WHERE v.slug = ? AND u.email = ?",
        )
        .bind(slug)
        .bind(email)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Revoke a user's access to a vault (idempotent).
    pub async fn revoke_acl(&self, email: &str, slug: &str) -> anyhow::Result<()> {
        sqlx::query(
            "DELETE FROM vault_acl \
             WHERE user_id = (SELECT id FROM users WHERE email = ?) \
             AND vault_id = (SELECT id FROM vaults WHERE slug = ?)",
        )
        .bind(email)
        .bind(slug)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Create a reader user directly (tests / future admin-ui).
    pub async fn create_user(&self, email: &str, password: &str, role: &str) -> anyhow::Result<()> {
        let hash = bcrypt::hash(password, bcrypt::DEFAULT_COST)?;
        sqlx::query("INSERT INTO users (email, password_hash, role) VALUES (?, ?, ?)")
            .bind(email)
            .bind(hash)
            .bind(role)
            .execute(&self.pool)
            .await?;
        // Join the default plan group when the builtin groups are provisioned
        // (REQ-GRP-006/007): readers get the `free` quota, admins the `admin`
        // one. A no-op when those groups don't exist (bare test stores).
        let default_group = if role == "admin" { "admin" } else { "free" };
        sqlx::query(
            "INSERT INTO group_members (group_id, user_id)
             SELECT g.id, u.id FROM groups g, users u
             WHERE g.name = ? AND u.email = ?
             ON CONFLICT DO NOTHING",
        )
        .bind(default_group)
        .bind(email)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Idempotently provision the builtin plan groups (REQ-GRP-006):
    /// `free` (2 personal vaults) and `admin` (unlimited).
    pub async fn ensure_builtin_groups(&self) -> anyhow::Result<()> {
        sqlx::query(
            "INSERT INTO groups (name, personal_vault_limit) VALUES ('free', 2)
             ON CONFLICT(name) DO NOTHING",
        )
        .execute(&self.pool)
        .await?;
        sqlx::query(
            "INSERT INTO groups (name, personal_vault_limit) VALUES ('admin', NULL)
             ON CONFLICT(name) DO NOTHING",
        )
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Idempotent boot sweep (REQ-GRP-007): every account lands in its default
    /// plan group — admins in `admin`, groupless readers in `free`. A user an
    /// admin already placed in a group is left untouched.
    pub async fn ensure_default_memberships(&self) -> anyhow::Result<()> {
        sqlx::query(
            "INSERT INTO group_members (group_id, user_id)
             SELECT g.id, u.id FROM groups g, users u
             WHERE g.name = 'admin' AND u.role = 'admin'
             ON CONFLICT DO NOTHING",
        )
        .execute(&self.pool)
        .await?;
        sqlx::query(
            "INSERT INTO group_members (group_id, user_id)
             SELECT g.id, u.id FROM groups g, users u
             WHERE g.name = 'free' AND u.role = 'reader'
               AND NOT EXISTS (SELECT 1 FROM group_members m WHERE m.user_id = u.id)
             ON CONFLICT DO NOTHING",
        )
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Anti-lockout fallback: if NO account has the admin role at boot, create
    /// (or re-promote) the well-known `admin`/`admin` account. Demoting the
    /// only admin would otherwise leave the instance unmanageable forever.
    /// A healthy instance (an admin exists) is left untouched.
    pub async fn ensure_fallback_admin(&self) -> anyhow::Result<()> {
        let any_admin: Option<(i64,)> =
            sqlx::query_as("SELECT id FROM users WHERE role = 'admin' LIMIT 1")
                .fetch_optional(&self.pool)
                .await?;
        if any_admin.is_some() {
            return Ok(());
        }
        let existing: Option<(i64,)> = sqlx::query_as("SELECT id FROM users WHERE email = 'admin'")
            .fetch_optional(&self.pool)
            .await?;
        if existing.is_some() {
            self.set_user_role("admin", "admin").await
        } else {
            self.create_user("admin", "admin", "admin").await
        }
    }

    /// Change a user's role (REQ-GRP-007) and fix their plan group: an admin
    /// joins `admin`; a reader leaves it and lands in `free` only when they
    /// have no other group. Non-default groups are left untouched.
    pub async fn set_user_role(&self, email: &str, role: &str) -> anyhow::Result<()> {
        anyhow::ensure!(role == "admin" || role == "reader", "unknown role {role}");
        sqlx::query("UPDATE users SET role = ? WHERE email = ?")
            .bind(role)
            .bind(email)
            .execute(&self.pool)
            .await?;
        if role == "reader" {
            sqlx::query(
                "DELETE FROM group_members
                 WHERE user_id = (SELECT id FROM users WHERE email = ?)
                   AND group_id = (SELECT id FROM groups WHERE name = 'admin')",
            )
            .bind(email)
            .execute(&self.pool)
            .await?;
        }
        let default_group = if role == "admin" { "admin" } else { "free" };
        sqlx::query(
            "INSERT INTO group_members (group_id, user_id)
             SELECT g.id, u.id FROM groups g, users u
             WHERE g.name = ? AND u.email = ?
               AND (u.role = 'admin'
                    OR NOT EXISTS (SELECT 1 FROM group_members m WHERE m.user_id = u.id))
             ON CONFLICT DO NOTHING",
        )
        .bind(default_group)
        .bind(email)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// List all users (admin-ui table).
    pub async fn list_users(&self) -> anyhow::Result<Vec<User>> {
        let rows: Vec<(i64, String, String, Option<String>)> =
            sqlx::query_as("SELECT id, email, role, display_name FROM users ORDER BY email")
                .fetch_all(&self.pool)
                .await?;
        Ok(rows
            .into_iter()
            .map(|(id, email, role, display_name)| User {
                id,
                email,
                role,
                display_name,
            })
            .collect())
    }

    /// Set the display name shown in the UI (Phase 9, REQ-ACC-002).
    /// The display name for the account menu (falls back to None → email).
    pub async fn display_name_for(&self, email: &str) -> anyhow::Result<Option<String>> {
        let row: Option<(Option<String>,)> =
            sqlx::query_as("SELECT display_name FROM users WHERE email = ?")
                .bind(email)
                .fetch_optional(&self.pool)
                .await?;
        Ok(row.and_then(|(n,)| n))
    }

    pub async fn set_display_name(&self, email: &str, name: &str) -> anyhow::Result<()> {
        let trimmed = name.trim();
        let value = if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        };
        sqlx::query("UPDATE users SET display_name = ? WHERE email = ?")
            .bind(value)
            .bind(email)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Role of a user (None if unknown email) — used by the admin gate.
    pub async fn role_for(&self, email: &str) -> anyhow::Result<Option<String>> {
        let row: Option<(String,)> = sqlx::query_as("SELECT role FROM users WHERE email = ?")
            .bind(email)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.map(|(r,)| r))
    }

    /// Delete a vault and its ACL rows (FK ON DELETE CASCADE handles the ACL).
    pub async fn delete_vault(&self, slug: &str) -> anyhow::Result<()> {
        sqlx::query("DELETE FROM vaults WHERE slug = ?")
            .bind(slug)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    // ---------- invitation tokens (Phase 5, REQ-EMAIL-005) ----------

    /// Store an invitation token (hashed). Single-use, expires after `ttl_secs`.
    pub async fn create_invitation(
        &self,
        token_hash: &str,
        email: &str,
        role: &str,
        ttl_secs: u64,
    ) -> anyhow::Result<()> {
        let expires_at = (self.unix_now() + ttl_secs) as i64;
        sqlx::query(
            "INSERT INTO invitations (token_hash, email, role, expires_at) VALUES (?, ?, ?, ?)",
        )
        .bind(token_hash)
        .bind(email)
        .bind(role)
        .bind(expires_at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Validate an invitation token: returns (email, role) if valid and unused.
    pub async fn validate_invitation(
        &self,
        token_hash: &str,
    ) -> anyhow::Result<Option<(String, String)>> {
        let row: Option<(String, String, i64, Option<i64>)> = sqlx::query_as(
            "SELECT email, role, expires_at, used_at FROM invitations WHERE token_hash = ?",
        )
        .bind(token_hash)
        .fetch_optional(&self.pool)
        .await?;
        match row {
            Some((email, role, expires_at, used_at))
                if used_at.is_none() && (expires_at as u64) > self.unix_now() =>
            {
                Ok(Some((email, role)))
            }
            _ => Ok(None),
        }
    }

    /// Consume an invitation: create the user with the given password, mark used.
    pub async fn consume_invitation(
        &self,
        token_hash: &str,
        password: &str,
    ) -> anyhow::Result<Option<String>> {
        let Some((email, role)) = self.validate_invitation(token_hash).await? else {
            return Ok(None);
        };
        self.create_user(&email, password, &role).await?;
        sqlx::query("UPDATE invitations SET used_at = ? WHERE token_hash = ?")
            .bind(self.unix_now() as i64)
            .bind(token_hash)
            .execute(&self.pool)
            .await?;
        Ok(Some(email))
    }

    // ---------- password reset tokens (REQ-AUTH-005) ----------

    /// Store a reset token (hashed) for a user. No user → no token (don't leak existence).
    pub async fn create_reset_token(
        &self,
        token_hash: &str,
        email: &str,
        ttl_secs: u64,
    ) -> anyhow::Result<()> {
        let user: Option<(i64,)> = sqlx::query_as("SELECT id FROM users WHERE email = ?")
            .bind(email)
            .fetch_optional(&self.pool)
            .await?;
        let Some((user_id,)) = user else {
            return Ok(());
        };
        let expires_at = (self.unix_now() + ttl_secs) as i64;
        sqlx::query("INSERT INTO reset_tokens (token_hash, user_id, expires_at) VALUES (?, ?, ?)")
            .bind(token_hash)
            .bind(user_id)
            .bind(expires_at)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Validate a reset token → true if valid and unused and not expired.
    pub async fn validate_reset_token(&self, token_hash: &str) -> anyhow::Result<Option<i64>> {
        let row: Option<(i64, i64, Option<i64>)> = sqlx::query_as(
            "SELECT user_id, expires_at, used_at FROM reset_tokens WHERE token_hash = ?",
        )
        .bind(token_hash)
        .fetch_optional(&self.pool)
        .await?;
        match row {
            Some((user_id, expires_at, used_at))
                if used_at.is_none() && (expires_at as u64) > self.unix_now() =>
            {
                Ok(Some(user_id))
            }
            _ => Ok(None),
        }
    }

    /// Consume a reset token: set the new password, mark used.
    pub async fn consume_reset_token(
        &self,
        token_hash: &str,
        password: &str,
    ) -> anyhow::Result<Option<i64>> {
        let Some(user_id) = self.validate_reset_token(token_hash).await? else {
            return Ok(None);
        };
        let hash = bcrypt::hash(password, bcrypt::DEFAULT_COST)?;
        sqlx::query("UPDATE users SET password_hash = ? WHERE id = ?")
            .bind(hash)
            .bind(user_id)
            .execute(&self.pool)
            .await?;
        sqlx::query("UPDATE reset_tokens SET used_at = ? WHERE token_hash = ?")
            .bind(self.unix_now() as i64)
            .bind(token_hash)
            .execute(&self.pool)
            .await?;
        Ok(Some(user_id))
    }

    // ---------- Phase 8: groups + personal vaults ----------

    /// Effective access of `email` on `slug`.
    ///
    /// Order matters:
    ///   1. admin sees everything (existing behaviour);
    ///   2. the owner of a personal vault always has Write on it;
    ///   3. otherwise the strongest role across the user's groups wins.
    pub async fn access_for(&self, email: &str, slug: &str) -> anyhow::Result<Access> {
        let row: Option<(String, Option<i64>)> =
            sqlx::query_as("SELECT v.scope, v.owner_id FROM vaults v WHERE v.slug = ?")
                .bind(slug)
                .fetch_optional(&self.pool)
                .await?;
        let Some((_scope, owner_id)) = row else {
            return Ok(Access::None);
        };

        let user: Option<(i64, String)> =
            sqlx::query_as("SELECT id, role FROM users WHERE email = ?")
                .bind(email)
                .fetch_optional(&self.pool)
                .await?;
        let Some((user_id, role)) = user else {
            return Ok(Access::None);
        };
        if role == "admin" {
            return Ok(Access::Write);
        }
        // Owner of a personal vault: full rights, no group row needed.
        if owner_id == Some(user_id) {
            return Ok(Access::Write);
        }

        let best: Option<(String,)> = sqlx::query_as(
            "SELECT a.role FROM vault_group_acl a
             JOIN group_members m ON m.group_id = a.group_id
             WHERE m.user_id = ? AND a.vault_id = (SELECT id FROM vaults WHERE slug = ?)
             ORDER BY CASE a.role WHEN 'write' THEN 0 ELSE 1 END
             LIMIT 1",
        )
        .bind(user_id)
        .bind(slug)
        .fetch_optional(&self.pool)
        .await?;
        let group_access = best.map(|(r,)| Access::parse(&r)).unwrap_or(Access::None);

        // 4. a direct email share (not hidden): reader → Read, writer → Write.
        //    The stronger of the group grant and the share wins.
        let share: Option<(String,)> = sqlx::query_as(
            "SELECT s.role FROM vault_shares s
             WHERE s.email = ? AND s.hidden = 0
               AND s.vault_id = (SELECT id FROM vaults WHERE slug = ?)",
        )
        .bind(email)
        .bind(slug)
        .fetch_optional(&self.pool)
        .await?;
        let share_access = share
            .map(|(r,)| Access::parse(if r == "writer" { "write" } else { "read" }))
            .unwrap_or(Access::None);
        Ok(group_access.max(share_access))
    }

    /// Vaults visible to `email`: their personal ones + the global ones their
    /// groups are allowed to read. Admins get everything (Phase 8).
    pub async fn accessible_vaults(&self, email: &str) -> anyhow::Result<Vec<AccessibleVault>> {
        let user: Option<(i64, String)> =
            sqlx::query_as("SELECT id, role FROM users WHERE email = ?")
                .bind(email)
                .fetch_optional(&self.pool)
                .await?;
        let Some((user_id, role)) = user else {
            return Ok(vec![]);
        };
        let is_admin = role == "admin";

        // Admins: everything.
        if is_admin {
            let rows: Vec<(i64, String, String, String, String, bool, String)> = sqlx::query_as(
                "SELECT v.id, v.slug, v.name, v.book_path, v.scope, \
                 v.keep_page_numbers, v.theme
                 FROM vaults v ORDER BY v.scope DESC, v.slug",
            )
            .fetch_all(&self.pool)
            .await?;
            return Ok(rows
                .into_iter()
                .map(
                    |(id, slug, name, book_path, scope, keep_page_numbers, theme)| {
                        AccessibleVault {
                            vault: Vault {
                                id,
                                slug,
                                name,
                                book_path,
                                scope: scope.clone(),
                                owner_email: None,
                                keep_page_numbers,
                                theme,
                            },
                            role: "write".to_string(),
                            personal: scope == "personal",
                            direct_share: false,
                        }
                    },
                )
                .collect());
        }

        let mut out: Vec<AccessibleVault> = Vec::new();

        // Personal vaults owned by this user.
        let own: Vec<(i64, String, String, String, String, bool, String)> = sqlx::query_as(
            "SELECT v.id, v.slug, v.name, v.book_path, u.email, \
             v.keep_page_numbers, v.theme
             FROM vaults v JOIN users u ON u.id = v.owner_id
             WHERE v.scope = 'personal' AND v.owner_id = ?
             ORDER BY v.slug",
        )
        .bind(user_id)
        .fetch_all(&self.pool)
        .await?;
        for (id, slug, name, book_path, email, keep_page_numbers, theme) in own {
            out.push(AccessibleVault {
                vault: Vault {
                    id,
                    slug,
                    name,
                    book_path,
                    scope: "personal".to_string(),
                    owner_email: Some(email),
                    keep_page_numbers,
                    theme,
                },
                role: "write".to_string(),
                personal: true,
                direct_share: false,
            });
        }

        // Global vaults granted through any of the user's groups. The strongest
        // role per vault wins, hence the GROUP BY + MAX-like CASE.
        let globals: Vec<(i64, String, String, String, String, bool, String)> = sqlx::query_as(
            "SELECT v.id, v.slug, v.name, v.book_path,
                    CASE WHEN MAX(CASE a.role WHEN 'write' THEN 1 ELSE 0 END) = 1
                         THEN 'write' ELSE 'read' END AS role,
                    v.keep_page_numbers, v.theme
             FROM vaults v
             JOIN vault_group_acl a ON a.vault_id = v.id
             JOIN group_members m ON m.group_id = a.group_id
             WHERE v.scope = 'global' AND m.user_id = ?
             GROUP BY v.id
             ORDER BY v.slug",
        )
        .bind(user_id)
        .fetch_all(&self.pool)
        .await?;
        for (id, slug, name, book_path, role, keep_page_numbers, theme) in globals {
            out.push(AccessibleVault {
                vault: Vault {
                    id,
                    slug,
                    name,
                    book_path,
                    scope: "global".to_string(),
                    owner_email: None,
                    keep_page_numbers,
                    theme,
                },
                role,
                personal: false,
                direct_share: false,
            });
        }

        // Direct email shares (not hidden). A vault already present (personal
        // or group-granted) is NOT duplicated — the stronger role wins; a
        // share-only row carries direct_share=true for the web layer.
        type ShareRow = (
            i64,
            String,
            String,
            String,
            String,
            String,
            Option<String>,
            bool,
            String,
        );
        let shares: Vec<ShareRow> = sqlx::query_as(
            "SELECT v.id, v.slug, v.name, v.book_path, v.scope, s.role, ou.email, \
                 v.keep_page_numbers, v.theme \
                 FROM vault_shares s \
                 JOIN vaults v ON v.id = s.vault_id \
                 LEFT JOIN users ou ON ou.id = v.owner_id \
                 WHERE s.email = ? AND s.hidden = 0 \
                 ORDER BY v.slug",
        )
        .bind(email)
        .fetch_all(&self.pool)
        .await?;
        for (id, slug, name, book_path, scope, share_role, owner_email, keep_page_numbers, theme) in
            shares
        {
            let role = if share_role == "writer" {
                "write"
            } else {
                "read"
            };
            if let Some(existing) = out.iter_mut().find(|av| av.vault.slug == slug) {
                if role == "write" && existing.role != "write" {
                    existing.role = "write".to_string();
                }
                continue;
            }
            out.push(AccessibleVault {
                vault: Vault {
                    id,
                    slug,
                    name,
                    book_path,
                    scope,
                    owner_email,
                    keep_page_numbers,
                    theme,
                },
                role: role.to_string(),
                personal: false,
                direct_share: true,
            });
        }
        Ok(out)
    }

    /// Create a personal vault owned by `email` (REQ-VLT-005), respecting the
    /// caller's group quota (REQ-VLT-008).
    pub async fn create_personal_vault(
        &self,
        email: &str,
        slug: &str,
        name: &str,
        book_path: &Path,
    ) -> anyhow::Result<()> {
        let owner: Option<(i64,)> = sqlx::query_as("SELECT id FROM users WHERE email = ?")
            .bind(email)
            .fetch_optional(&self.pool)
            .await?;
        let Some((owner_id,)) = owner else {
            anyhow::bail!("cannot create a vault for an unknown user");
        };
        // Quota (REQ-VLT-008): a member cannot create more personal vaults than
        // their most permissive group allows. Shared/global vaults never count.
        if let Some(limit) = self.effective_personal_vault_limit(email).await? {
            let used = self.count_personal_vaults(email).await?;
            if used >= limit {
                anyhow::bail!(
                    "personal vault limit reached: {used}/{limit} — ask an admin for a larger group"
                );
            }
        }
        let path_str = book_path.display().to_string();
        sqlx::query(
            "INSERT INTO vaults (slug, name, book_path, scope, owner_id)
             VALUES (?, ?, ?, 'personal', ?)",
        )
        .bind(slug)
        .bind(name)
        .bind(path_str)
        .bind(owner_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Delete a PERSONAL vault owned by `email` — owner-only, and the freed
    /// quota slot is immediately reusable. Returns whether a row went away.
    pub async fn delete_personal_vault(&self, email: &str, slug: &str) -> anyhow::Result<bool> {
        let res = sqlx::query(
            "DELETE FROM vaults
             WHERE slug = ? AND scope = 'personal'
               AND owner_id = (SELECT id FROM users WHERE email = ?)",
        )
        .bind(slug)
        .bind(email)
        .execute(&self.pool)
        .await?;
        Ok(res.rows_affected() > 0)
    }

    /// The upstream URL a vault was loaded from (None = local/legacy).
    pub async fn vault_source(&self, slug: &str) -> anyhow::Result<Option<String>> {
        let row: Option<(Option<String>,)> =
            sqlx::query_as("SELECT source_url FROM vaults WHERE slug = ?")
                .bind(slug)
                .fetch_optional(&self.pool)
                .await?;
        Ok(row.and_then(|(v,)| v))
    }

    /// Remember where a vault came from (set at load time).
    pub async fn set_vault_source(&self, slug: &str, url: &str) -> anyhow::Result<()> {
        sqlx::query("UPDATE vaults SET source_url = ? WHERE slug = ?")
            .bind(url)
            .bind(slug)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Remember the latest OKF conformance scan (set at refresh/register;
    /// best-effort callers). Opaque JSON text — serde validates in Rust (D-03).
    pub async fn set_vault_okf(&self, slug: &str, json: &str) -> anyhow::Result<()> {
        sqlx::query("UPDATE vaults SET okf_json = ? WHERE slug = ?")
            .bind(json)
            .bind(slug)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// The stored OKF conformance JSON (None = never scanned; unknown slug
    /// collapses to the same None — no existence leak, T-18-04).
    pub async fn vault_okf(&self, slug: &str) -> anyhow::Result<Option<String>> {
        let row: Option<(Option<String>,)> =
            sqlx::query_as("SELECT okf_json FROM vaults WHERE slug = ?")
                .bind(slug)
                .fetch_optional(&self.pool)
                .await?;
        Ok(row.and_then(|(v,)| v))
    }

    // ─── Phase 22 / PLAN 22-01: vault-ops storage (OPS-01, OPS-02) ─────────

    /// Per-vault auto-refresh interval in seconds (D-02). NULL or 0 =
    /// disabled — the scheduler only refreshes vaults with secs > 0.
    pub async fn set_auto_refresh_secs(&self, slug: &str, secs: Option<i64>) -> anyhow::Result<()> {
        sqlx::query("UPDATE vaults SET auto_refresh_secs = ? WHERE slug = ?")
            .bind(secs)
            .bind(slug)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// The configured auto-refresh interval in seconds (None = never set).
    pub async fn auto_refresh_secs(&self, slug: &str) -> anyhow::Result<Option<i64>> {
        let row: Option<(Option<i64>,)> =
            sqlx::query_as("SELECT auto_refresh_secs FROM vaults WHERE slug = ?")
                .bind(slug)
                .fetch_optional(&self.pool)
                .await?;
        Ok(row.and_then(|(v,)| v))
    }

    /// Stamp a successful auto-refresh with the server clock (same convention
    /// as `seed_vault`) and clear the previous error in the same UPDATE
    /// (D-02/D-06): a success never leaves a stale error behind.
    pub async fn mark_auto_refresh_ok(&self, slug: &str) -> anyhow::Result<()> {
        sqlx::query(
            "UPDATE vaults
             SET last_auto_refresh = datetime('now'),
                 last_auto_refresh_error = NULL
             WHERE slug = ?",
        )
        .bind(slug)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Record the last auto-refresh failure message (D-06), clipped to
    /// [`MAX_AUTO_REFRESH_ERROR_CHARS`] at a char boundary (T-22-03, mirrors
    /// `clip_miss_path` in src/okf.rs). Never advances `last_auto_refresh` —
    /// a failed run retries on the next tick.
    pub async fn set_auto_refresh_error(&self, slug: &str, msg: &str) -> anyhow::Result<()> {
        let clipped: String = msg.chars().take(MAX_AUTO_REFRESH_ERROR_CHARS).collect();
        sqlx::query("UPDATE vaults SET last_auto_refresh_error = ? WHERE slug = ?")
            .bind(clipped)
            .bind(slug)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// The last successful auto-refresh timestamp (None = never succeeded).
    pub async fn last_auto_refresh(&self, slug: &str) -> anyhow::Result<Option<String>> {
        let row: Option<(Option<String>,)> =
            sqlx::query_as("SELECT last_auto_refresh FROM vaults WHERE slug = ?")
                .bind(slug)
                .fetch_optional(&self.pool)
                .await?;
        Ok(row.and_then(|(t,)| t))
    }

    /// The last auto-refresh failure message (None = no pending failure;
    /// cleared by `mark_auto_refresh_ok`, D-06).
    pub async fn last_auto_refresh_error(&self, slug: &str) -> anyhow::Result<Option<String>> {
        let row: Option<(Option<String>,)> =
            sqlx::query_as("SELECT last_auto_refresh_error FROM vaults WHERE slug = ?")
                .bind(slug)
                .fetch_optional(&self.pool)
                .await?;
        Ok(row.and_then(|(t,)| t))
    }

    /// Vaults whose auto-refresh is due right now (D-04): opted in
    /// (secs > 0) AND (never ran OR the interval elapsed since
    /// `last_auto_refresh`). Both timestamp sides are SQLite-generated
    /// 'YYYY-MM-DD HH:MM:SS' UTC strings, so the text comparison is
    /// chronological.
    pub async fn auto_refresh_due_slugs(&self) -> anyhow::Result<Vec<String>> {
        let rows: Vec<(String,)> = sqlx::query_as(
            "SELECT slug FROM vaults
             WHERE auto_refresh_secs IS NOT NULL AND auto_refresh_secs > 0
               AND (last_auto_refresh IS NULL
                    OR last_auto_refresh <= datetime('now', '-' || auto_refresh_secs || ' seconds'))
             ORDER BY slug",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(|(s,)| s).collect())
    }

    /// Remember the latest dead-links scan (set at refresh; best-effort).
    /// Opaque JSON text — serde validates at the read sites, never here (D-10).
    pub async fn set_vault_dead_links(&self, slug: &str, json: &str) -> anyhow::Result<()> {
        sqlx::query("UPDATE vaults SET dead_links_json = ? WHERE slug = ?")
            .bind(json)
            .bind(slug)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// The stored dead-links JSON (None = never scanned; unknown slug
    /// collapses to the same None — same rule as `vault_okf`).
    pub async fn vault_dead_links(&self, slug: &str) -> anyhow::Result<Option<String>> {
        let row: Option<(Option<String>,)> =
            sqlx::query_as("SELECT dead_links_json FROM vaults WHERE slug = ?")
                .bind(slug)
                .fetch_optional(&self.pool)
                .await?;
        Ok(row.and_then(|(v,)| v))
    }

    /// The vault name (for rebuilds).
    pub async fn vault_name(&self, slug: &str) -> anyhow::Result<Option<String>> {
        let row: Option<(String,)> = sqlx::query_as("SELECT name FROM vaults WHERE slug = ?")
            .bind(slug)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.map(|(n,)| n))
    }

    /// When the vault was last refreshed/re-synced (stats panel, REQ-VLT-011).
    pub async fn vault_last_refreshed(&self, slug: &str) -> anyhow::Result<Option<String>> {
        let row: Option<(Option<String>,)> =
            sqlx::query_as("SELECT last_refreshed_at FROM vaults WHERE slug = ?")
                .bind(slug)
                .fetch_optional(&self.pool)
                .await?;
        Ok(row.and_then(|(t,)| t))
    }

    /// How many personal vaults `email` owns (REQ-VLT-008).
    pub async fn count_personal_vaults(&self, email: &str) -> anyhow::Result<i64> {
        let (n,): (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM vaults v
             JOIN users u ON u.id = v.owner_id
             WHERE u.email = ? AND v.scope = 'personal'",
        )
        .bind(email)
        .fetch_one(&self.pool)
        .await?;
        Ok(n)
    }

    /// How many personal vaults `email` may create (REQ-GRP-008).
    /// `None` = unlimited (a user in no group, or in a group with a NULL limit).
    /// The most permissive group wins: NULL beats any number, otherwise max.
    pub async fn effective_personal_vault_limit(&self, email: &str) -> anyhow::Result<Option<i64>> {
        let limits: Vec<(Option<i64>,)> = sqlx::query_as(
            "SELECT g.personal_vault_limit
             FROM groups g
             JOIN group_members m ON m.group_id = g.id
             JOIN users u ON u.id = m.user_id
             WHERE u.email = ?",
        )
        .bind(email)
        .fetch_all(&self.pool)
        .await?;
        if limits.iter().any(|(l,)| l.is_none()) {
            return Ok(None);
        }
        Ok(limits.into_iter().filter_map(|(l,)| l).max())
    }

    // ---------- groups ----------

    pub async fn create_group(&self, name: &str) -> anyhow::Result<i64> {
        let res = sqlx::query("INSERT INTO groups (name) VALUES (?)")
            .bind(name.trim())
            .execute(&self.pool)
            .await?;
        Ok(res.last_insert_rowid())
    }

    pub async fn list_groups(&self) -> anyhow::Result<Vec<(i64, String, i64, Option<i64>)>> {
        // (id, name, member count, personal_vault_limit) — limit NULL = unlimited.
        let rows: Vec<(i64, String, i64, Option<i64>)> = sqlx::query_as(
            "SELECT g.id, g.name, COUNT(m.user_id), g.personal_vault_limit
             FROM groups g LEFT JOIN group_members m ON m.group_id = g.id
             GROUP BY g.id ORDER BY g.name",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    /// Set the per-group personal vault creation limit (REQ-GRP-005).
    /// `None` = unlimited.
    pub async fn set_group_limit(&self, group_id: i64, limit: Option<i64>) -> anyhow::Result<()> {
        sqlx::query("UPDATE groups SET personal_vault_limit = ? WHERE id = ?")
            .bind(limit)
            .bind(group_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn rename_group(&self, group_id: i64, name: &str) -> anyhow::Result<()> {
        sqlx::query("UPDATE groups SET name = ? WHERE id = ?")
            .bind(name.trim())
            .bind(group_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Deleting a group cascades to its members AND its vault ACLs.
    pub async fn delete_group(&self, group_id: i64) -> anyhow::Result<()> {
        sqlx::query("DELETE FROM groups WHERE id = ?")
            .bind(group_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn add_group_member(&self, group_id: i64, email: &str) -> anyhow::Result<bool> {
        let user: Option<(i64,)> = sqlx::query_as("SELECT id FROM users WHERE email = ?")
            .bind(email)
            .fetch_optional(&self.pool)
            .await?;
        let Some((user_id,)) = user else {
            return Ok(false);
        };
        sqlx::query("INSERT OR IGNORE INTO group_members (group_id, user_id) VALUES (?, ?)")
            .bind(group_id)
            .bind(user_id)
            .execute(&self.pool)
            .await?;
        Ok(true)
    }

    pub async fn remove_group_member(&self, group_id: i64, email: &str) -> anyhow::Result<bool> {
        let res = sqlx::query(
            "DELETE FROM group_members
             WHERE group_id = ?
               AND user_id = (SELECT id FROM users WHERE email = ?)",
        )
        .bind(group_id)
        .bind(email)
        .execute(&self.pool)
        .await?;
        Ok(res.rows_affected() > 0)
    }

    /// Members of a group (email list, sorted).
    pub async fn group_members(&self, group_id: i64) -> anyhow::Result<Vec<String>> {
        let rows: Vec<(String,)> = sqlx::query_as(
            "SELECT u.email FROM group_members m
             JOIN users u ON u.id = m.user_id
             WHERE m.group_id = ? ORDER BY u.email",
        )
        .bind(group_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(|(e,)| e).collect())
    }

    /// Groups a user belongs to: `(id, name)` sorted by name — the reversed
    /// join of `group_members`, needed by the SSO group-sync diff (plan 17-04,
    /// D-09: per-user recompute over the managed set).
    pub async fn group_memberships_for_user(
        &self,
        user_id: i64,
    ) -> anyhow::Result<Vec<(i64, String)>> {
        let rows: Vec<(i64, String)> = sqlx::query_as(
            "SELECT g.id, g.name FROM groups g
             JOIN group_members m ON m.group_id = g.id
             WHERE m.user_id = ? ORDER BY g.name",
        )
        .bind(user_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    /// Resolve a group by exact name (`None` when absent). The SSO group sync
    /// maps claim targets by name and must NEVER auto-create groups — an
    /// unknown target is skipped with a deny log (plan 17-04, T-17-16).
    pub async fn group_id_for_name(&self, name: &str) -> anyhow::Result<Option<i64>> {
        let row: Option<(i64,)> = sqlx::query_as("SELECT id FROM groups WHERE name = ?")
            .bind(name)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.map(|(id,)| id))
    }

    /// Assign a group a role on a vault ('read' | 'write', REQ-VLT-004).
    pub async fn set_vault_group_role(
        &self,
        slug: &str,
        group_id: i64,
        role: &str,
    ) -> anyhow::Result<()> {
        sqlx::query(
            "INSERT INTO vault_group_acl (vault_id, group_id, role)
             VALUES ((SELECT id FROM vaults WHERE slug = ?), ?, ?)
             ON CONFLICT (vault_id, group_id) DO UPDATE SET role = excluded.role",
        )
        .bind(slug)
        .bind(group_id)
        .bind(role)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn clear_vault_group_role(&self, slug: &str, group_id: i64) -> anyhow::Result<()> {
        sqlx::query(
            "DELETE FROM vault_group_acl
             WHERE group_id = ? AND vault_id = (SELECT id FROM vaults WHERE slug = ?)",
        )
        .bind(group_id)
        .bind(slug)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Group id → role, for the admin vault-assignment UI.
    pub async fn vault_group_roles(
        &self,
        slug: &str,
    ) -> anyhow::Result<Vec<(i64, String, String)>> {
        let rows: Vec<(i64, String, String)> = sqlx::query_as(
            "SELECT a.group_id, g.name, a.role
             FROM vault_group_acl a JOIN groups g ON g.id = a.group_id
             WHERE a.vault_id = (SELECT id FROM vaults WHERE slug = ?)
             ORDER BY g.name",
        )
        .bind(slug)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    // ---------- Phase 10.1: direct email sharing (REQ-VLT-010) ----------

    /// Share a vault with an email as `reader` or `writer` (upsert).
    /// Re-sharing the same email updates the role and clears `hidden`.
    /// The email may be unknown — the share resolves when that user registers.
    pub async fn share_vault(&self, slug: &str, email: &str, role: &str) -> anyhow::Result<()> {
        anyhow::ensure!(
            role == "reader" || role == "writer",
            "unknown share role {role}"
        );
        let exists: Option<(i64,)> = sqlx::query_as("SELECT id FROM vaults WHERE slug = ?")
            .bind(slug)
            .fetch_optional(&self.pool)
            .await?;
        anyhow::ensure!(exists.is_some(), "unknown vault {slug}");
        sqlx::query(
            "INSERT INTO vault_shares (vault_id, email, role) \
             VALUES ((SELECT id FROM vaults WHERE slug = ?), ?, ?) \
             ON CONFLICT(vault_id, email) DO UPDATE SET role = excluded.role, hidden = 0",
        )
        .bind(slug)
        .bind(email)
        .bind(role)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// The owner's share list for a vault: (email, role, hidden, created_at),
    /// hidden rows included (they only hide the vault for the sharee).
    pub async fn list_shares(
        &self,
        slug: &str,
    ) -> anyhow::Result<Vec<(String, String, bool, String)>> {
        let rows: Vec<(String, String, bool, String)> = sqlx::query_as(
            "SELECT s.email, s.role, s.hidden, s.created_at FROM vault_shares s \
             WHERE s.vault_id = (SELECT id FROM vaults WHERE slug = ?) \
             ORDER BY s.email",
        )
        .bind(slug)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    /// Revoke a share outright (row deleted). `false` if there was no such share.
    pub async fn revoke_share(&self, slug: &str, email: &str) -> anyhow::Result<bool> {
        let res = sqlx::query(
            "DELETE FROM vault_shares \
             WHERE email = ? \
               AND vault_id = (SELECT id FROM vaults WHERE slug = ?)",
        )
        .bind(email)
        .bind(slug)
        .execute(&self.pool)
        .await?;
        Ok(res.rows_affected() > 0)
    }

    /// "Remove from my view": hide the share for that sharee only. The row
    /// survives (the owner's share list is unchanged). `false` if no row.
    pub async fn hide_share(&self, slug: &str, email: &str) -> anyhow::Result<bool> {
        let res = sqlx::query(
            "UPDATE vault_shares SET hidden = 1 \
             WHERE email = ? \
               AND vault_id = (SELECT id FROM vaults WHERE slug = ?)",
        )
        .bind(email)
        .bind(slug)
        .execute(&self.pool)
        .await?;
        Ok(res.rows_affected() > 0)
    }

    /// May `email` share the vault further? Admins and the owner always can;
    /// a sharee only when the vault's `allow_reshare` toggle is on AND their
    /// own share is present and not hidden.
    pub async fn can_share(&self, email: &str, slug: &str) -> anyhow::Result<bool> {
        if self.role_for(email).await?.as_deref() == Some("admin") {
            return Ok(true);
        }
        let owner: Option<(i64,)> = sqlx::query_as(
            "SELECT v.id FROM vaults v \
             JOIN users u ON u.id = v.owner_id \
             WHERE v.slug = ? AND u.email = ?",
        )
        .bind(slug)
        .bind(email)
        .fetch_optional(&self.pool)
        .await?;
        if owner.is_some() {
            return Ok(true);
        }
        let sharee: Option<(i64,)> = sqlx::query_as(
            "SELECT v.id FROM vaults v \
             JOIN vault_shares s ON s.vault_id = v.id \
             WHERE v.slug = ? AND s.email = ? AND s.hidden = 0 AND v.allow_reshare = 1",
        )
        .bind(slug)
        .bind(email)
        .fetch_optional(&self.pool)
        .await?;
        Ok(sharee.is_some())
    }

    /// Current value of the re-share toggle (prefills the owner's Edit form).
    pub async fn allow_reshare(&self, slug: &str) -> anyhow::Result<bool> {
        let row: Option<(i64,)> = sqlx::query_as("SELECT allow_reshare FROM vaults WHERE slug = ?")
            .bind(slug)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.map(|(v,)| v != 0).unwrap_or(false))
    }

    /// Vault-level re-share toggle (part of the owner's Edit form).
    pub async fn set_allow_reshare(&self, slug: &str, on: bool) -> anyhow::Result<()> {
        sqlx::query("UPDATE vaults SET allow_reshare = ? WHERE slug = ?")
            .bind(on)
            .bind(slug)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Current value of the keep-page-numbers toggle (prefills the Edit form).
    pub async fn keep_page_numbers(&self, slug: &str) -> anyhow::Result<bool> {
        let row: Option<(i64,)> =
            sqlx::query_as("SELECT keep_page_numbers FROM vaults WHERE slug = ?")
                .bind(slug)
                .fetch_optional(&self.pool)
                .await?;
        Ok(row.map(|(v,)| v != 0).unwrap_or(false))
    }

    /// Per-vault keep-page-numbers toggle (part of the owner's Edit form).
    pub async fn set_keep_page_numbers(&self, slug: &str, on: bool) -> anyhow::Result<()> {
        sqlx::query("UPDATE vaults SET keep_page_numbers = ? WHERE slug = ?")
            .bind(on)
            .bind(slug)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Current mdBook theme choice (`""` = auto; prefills the Edit form).
    pub async fn theme(&self, slug: &str) -> anyhow::Result<String> {
        let row: Option<(String,)> = sqlx::query_as("SELECT theme FROM vaults WHERE slug = ?")
            .bind(slug)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.map(|(t,)| t).unwrap_or_default())
    }

    /// Per-vault mdBook theme (part of the owner's Edit form; the caller is
    /// responsible for the server-side whitelist — D-07).
    pub async fn set_theme(&self, slug: &str, theme: &str) -> anyhow::Result<()> {
        sqlx::query("UPDATE vaults SET theme = ? WHERE slug = ?")
            .bind(theme)
            .bind(slug)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Rename a vault. The slug is deliberately NOT changed so existing links,
    /// ACL rows and shares stay valid.
    pub async fn rename_vault(&self, slug: &str, name: &str) -> anyhow::Result<()> {
        sqlx::query("UPDATE vaults SET name = ? WHERE slug = ?")
            .bind(name)
            .bind(slug)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Whether an account with this email exists (drives the "pending share"
    /// hint on the owner's share form).
    pub async fn user_exists(&self, email: &str) -> anyhow::Result<bool> {
        let row: Option<(i64,)> = sqlx::query_as("SELECT id FROM users WHERE email = ?")
            .bind(email)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.is_some())
    }

    /// Boot sweep (like `ensure_default_memberships`): grant every existing
    /// group `read` on a vault. Idempotent — existing roles are never
    /// downgraded (INSERT OR IGNORE on the (vault_id, group_id) PK).
    pub async fn grant_vault_to_all_groups(&self, slug: &str) -> anyhow::Result<()> {
        sqlx::query(
            "INSERT OR IGNORE INTO vault_group_acl (vault_id, group_id, role) \
             SELECT v.id, g.id, 'read' FROM vaults v, groups g WHERE v.slug = ?",
        )
        .bind(slug)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    // ─── Access log (Phase 10.1, REQ-VLT-011) ────────────────────────────

    /// Record one page view. Callers spawn this fire-and-forget and ignore
    /// errors — stats must never break a request. `source` is 'web', 'mcp'
    /// or 'api' (CHECK-enforced since migration 0014, D-07).
    pub async fn log_access(
        &self,
        email: &str,
        slug: &str,
        source: &str,
        path: &str,
    ) -> anyhow::Result<()> {
        sqlx::query("INSERT INTO access_log (vault_slug, email, source, path) VALUES (?, ?, ?, ?)")
            .bind(slug)
            .bind(email)
            .bind(source)
            .bind(path)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Per-day hit counts split by source, newest day first, capped at the
    /// 90-day retention window (LIMIT 90). `days` bounds the window (D-06:
    /// the modifier is always bound as a parameter, never concatenated).
    pub async fn stats_per_day(
        &self,
        slug: &str,
        days: i64,
    ) -> anyhow::Result<Vec<(String, String, i64)>> {
        Ok(sqlx::query_as(
            "SELECT date(ts) d, source, COUNT(*) FROM access_log \
             WHERE vault_slug = ? AND ts >= datetime('now', ?) \
             GROUP BY d, source ORDER BY d DESC LIMIT 90",
        )
        .bind(slug)
        .bind(format!("-{days} days"))
        .fetch_all(&self.pool)
        .await?)
    }

    /// Top 10 most-hit web paths for a vault within `days` (mcp hits excluded).
    pub async fn stats_top_pages(
        &self,
        slug: &str,
        days: i64,
    ) -> anyhow::Result<Vec<(String, i64)>> {
        Ok(sqlx::query_as(
            "SELECT path, COUNT(*) FROM access_log \
             WHERE vault_slug = ? AND source = 'web' AND ts >= datetime('now', ?) \
             GROUP BY path ORDER BY COUNT(*) DESC LIMIT 10",
        )
        .bind(slug)
        .bind(format!("-{days} days"))
        .fetch_all(&self.pool)
        .await?)
    }

    /// Total hits by one sharee on one vault, across all sources, within
    /// `days`.
    pub async fn stats_own_count(&self, slug: &str, email: &str, days: i64) -> anyhow::Result<i64> {
        let (n,): (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM access_log \
             WHERE vault_slug = ? AND email = ? AND ts >= datetime('now', ?)",
        )
        .bind(slug)
        .bind(email)
        .bind(format!("-{days} days"))
        .fetch_one(&self.pool)
        .await?;
        Ok(n)
    }

    /// 90-day retention sweep (REQ-VLT-011): delete rows older than 90 days,
    /// return the deleted count. Called once at boot from `main::serve`.
    pub async fn prune_access_log(&self) -> anyhow::Result<u64> {
        let r = sqlx::query("DELETE FROM access_log WHERE ts < datetime('now', '-90 days')")
            .execute(&self.pool)
            .await?;
        Ok(r.rows_affected())
    }

    // ─── Detailed MCP activity + search queries (Phase 19, D-01/D-04) ─────

    /// Record one vault-scoped MCP tool call (D-01): request (tool + args)
    /// and outcome (status, latency, size, excerpt). Callers spawn this
    /// fire-and-forget and ignore errors — logging must never break the
    /// request (STAT-05). `args`/`excerpt` are capped at 200 chars by the
    /// caller; full response bodies are NEVER stored.
    #[allow(clippy::too_many_arguments)] // signature pinned by 19-01 plan for 19-02 callers
    pub async fn log_mcp_activity(
        &self,
        email: &str,
        slug: &str,
        tool: &str,
        args: &str,
        status: &str,
        latency_ms: i64,
        resp_size: i64,
        excerpt: &str,
    ) -> anyhow::Result<()> {
        sqlx::query(
            "INSERT INTO mcp_activity (vault_slug, email, tool, args, status, \
             latency_ms, resp_size, excerpt) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(slug)
        .bind(email)
        .bind(tool)
        .bind(args)
        .bind(status)
        .bind(latency_ms)
        .bind(resp_size)
        .bind(excerpt)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Recent MCP activity rows for a vault, newest first: at most `limit`
    /// rows within `days`. Returns `(ts, tool, email, args, status,
    /// latency_ms, resp_size, excerpt)` — the 19-04 MCP activity section.
    pub async fn recent_mcp_activity(
        &self,
        slug: &str,
        days: i64,
        limit: i64,
    ) -> anyhow::Result<Vec<(String, String, String, String, String, i64, i64, String)>> {
        Ok(sqlx::query_as(
            "SELECT ts, tool, email, args, status, latency_ms, resp_size, excerpt \
             FROM mcp_activity WHERE vault_slug = ? AND ts >= datetime('now', ?) \
             ORDER BY ts DESC, id DESC LIMIT ?",
        )
        .bind(slug)
        .bind(format!("-{days} days"))
        .bind(limit)
        .fetch_all(&self.pool)
        .await?)
    }

    /// 90-day retention sweep for the detailed MCP log (STAT-05): same
    /// convention as `prune_access_log`. Called at boot from `main::serve`.
    pub async fn prune_mcp_activity(&self) -> anyhow::Result<u64> {
        let r = sqlx::query("DELETE FROM mcp_activity WHERE ts < datetime('now', '-90 days')")
            .execute(&self.pool)
            .await?;
        Ok(r.rows_affected())
    }

    /// Record one search (D-04): raw query text, one row per searched vault,
    /// `source` is 'mcp' or 'api' (CHECK-enforced by migration 0014). Best-
    /// effort like `log_mcp_activity`.
    pub async fn log_search_query(
        &self,
        email: &str,
        slug: &str,
        query: &str,
        source: &str,
    ) -> anyhow::Result<()> {
        // R-19-03: store chokepoint — trim, skip blank, cap at 200 chars
        // (UTF-8-safe) to match the args/excerpt discipline elsewhere.
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return Ok(());
        }
        let capped: String = trimmed.chars().take(200).collect();
        sqlx::query(
            "INSERT INTO search_queries (vault_slug, email, query, source) VALUES (?, ?, ?, ?)",
        )
        .bind(slug)
        .bind(email)
        .bind(&capped)
        .bind(source)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Top queries within `days`, most-counted first, ties broken by query
    /// ASC (D-04 top-queries display).
    pub async fn top_search_queries(
        &self,
        slug: &str,
        days: i64,
        limit: i64,
    ) -> anyhow::Result<Vec<(String, i64)>> {
        Ok(sqlx::query_as(
            "SELECT query, COUNT(*) c FROM search_queries \
             WHERE vault_slug = ? AND ts >= datetime('now', ?) \
             GROUP BY query ORDER BY c DESC, query ASC LIMIT ?",
        )
        .bind(slug)
        .bind(format!("-{days} days"))
        .bind(limit)
        .fetch_all(&self.pool)
        .await?)
    }

    /// Raw query strings within `days`, newest first (input for the 19-04
    /// top-words tokenizer).
    pub async fn recent_search_queries(
        &self,
        slug: &str,
        days: i64,
        limit: i64,
    ) -> anyhow::Result<Vec<String>> {
        let rows: Vec<(String,)> = sqlx::query_as(
            "SELECT query FROM search_queries \
             WHERE vault_slug = ? AND ts >= datetime('now', ?) \
             ORDER BY ts DESC, id DESC LIMIT ?",
        )
        .bind(slug)
        .bind(format!("-{days} days"))
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(|(q,)| q).collect())
    }

    /// 90-day retention sweep for the search-query log (STAT-05): same
    /// convention as `prune_access_log`. Called at boot from `main::serve`.
    pub async fn prune_search_queries(&self) -> anyhow::Result<u64> {
        let r = sqlx::query("DELETE FROM search_queries WHERE ts < datetime('now', '-90 days')")
            .execute(&self.pool)
            .await?;
        Ok(r.rows_affected())
    }

    // ─── OIDC identities + auth audit (Phase 17, D-11 / D-05) ─────────────

    /// Link an external OIDC identity to a local user. INSERT OR IGNORE:
    /// `false` means the (provider, iss, sub) triple is already linked —
    /// UNIQUE(provider, iss, sub) makes a second link a no-op, never a
    /// duplicate row (T-17-02).
    pub async fn link_identity(
        &self,
        provider: &str,
        iss: &str,
        sub: &str,
        user_id: i64,
    ) -> anyhow::Result<bool> {
        let r = sqlx::query(
            "INSERT OR IGNORE INTO user_identities (provider, iss, sub, user_id) \
             VALUES (?, ?, ?, ?)",
        )
        .bind(provider)
        .bind(iss)
        .bind(sub)
        .bind(user_id)
        .execute(&self.pool)
        .await?;
        Ok(r.rows_affected() == 1)
    }

    /// The identity linked to a local user: (provider, iss, sub). `None` for
    /// password-only accounts (drives the "linked via SSO" indicator, D-13).
    pub async fn identity_for_user(
        &self,
        user_id: i64,
    ) -> anyhow::Result<Option<(String, String, String)>> {
        let row =
            sqlx::query("SELECT provider, iss, sub FROM user_identities WHERE user_id = ? LIMIT 1")
                .bind(user_id)
                .fetch_optional(&self.pool)
                .await?;
        Ok(row.map(|r| {
            use sqlx::Row;
            (
                r.get::<String, _>("provider"),
                r.get::<String, _>("iss"),
                r.get::<String, _>("sub"),
            )
        }))
    }

    /// The local user behind an external identity: (id, email, role). This is
    /// the authoritative returning-user lookup — email is never the join key
    /// after first link (D-03).
    pub async fn user_by_provider_iss_sub(
        &self,
        provider: &str,
        iss: &str,
        sub: &str,
    ) -> anyhow::Result<Option<(i64, String, String)>> {
        let row = sqlx::query(
            "SELECT u.id, u.email, u.role FROM user_identities i \
             JOIN users u ON u.id = i.user_id \
             WHERE i.provider = ? AND i.iss = ? AND i.sub = ? LIMIT 1",
        )
        .bind(provider)
        .bind(iss)
        .bind(sub)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|r| {
            use sqlx::Row;
            (
                r.get::<i64, _>("id"),
                r.get::<String, _>("email"),
                r.get::<String, _>("role"),
            )
        }))
    }

    /// Record one auth event (link / provision / deny / demote / group_sync).
    /// Callers treat this as best-effort: errors must be logged and swallowed,
    /// never propagated into a response (mirrors `log_vault_change`). `kind`
    /// is CHECK-enforced by migration 0012; rows carry actor + iss + sub +
    /// short `detail` only — never tokens or codes (T-17-04).
    pub async fn log_auth_event(
        &self,
        kind: &str,
        actor_email: &str,
        iss: &str,
        sub: &str,
        detail: &str,
    ) -> anyhow::Result<()> {
        sqlx::query(
            "INSERT INTO auth_events (kind, actor_email, iss, sub, detail) \
             VALUES (?, ?, ?, ?, ?)",
        )
        .bind(kind)
        .bind(actor_email)
        .bind(iss)
        .bind(sub)
        .bind(detail)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Count `auth_events` rows with the given kind + detail (audit read surface
    /// used by the SSO tests; never exposes tokens/codes — none are stored).
    pub async fn count_auth_events(&self, kind: &str, detail: &str) -> anyhow::Result<u64> {
        let row = sqlx::query("SELECT COUNT(*) FROM auth_events WHERE kind = ? AND detail = ?")
            .bind(kind)
            .bind(detail)
            .fetch_one(&self.pool)
            .await?;
        use sqlx::Row;
        Ok(row.get::<i64, _>(0) as u64)
    }

    /// 90-day retention sweep for `auth_events` (same window and call site as
    /// `prune_access_log`): delete rows older than 90 days, return the count.
    pub async fn prune_auth_events(&self) -> anyhow::Result<u64> {
        let r = sqlx::query("DELETE FROM auth_events WHERE ts < datetime('now', '-90 days')")
            .execute(&self.pool)
            .await?;
        Ok(r.rows_affected())
    }

    /// SSO email lookup — **the D-12 normalization rule, documented here**:
    /// SSO email matching normalizes with `trim() + to_ascii_lowercase()` and
    /// matches via `LOWER(email) = ?`; password login ([`Store::verify_login`],
    /// `WHERE email = ?`) does exact BINARY matching — a deliberate divergence:
    /// IdP emails are user-supplied at the IdP and case varies, and
    /// provisioned emails are stored lowercase. The input is expected to be
    /// already normalized by the caller (the helper re-applies the rule
    /// idempotently as defense-in-depth). `LOWER(email)` on the column side
    /// cannot use an index — a full scan, acceptable at MoriNet scale.
    /// Returns `(id, email, role)` with the row's email verbatim as stored.
    pub async fn user_by_email_normalized(
        &self,
        email: &str,
    ) -> anyhow::Result<Option<(i64, String, String)>> {
        let norm = email.trim().to_ascii_lowercase();
        let row = sqlx::query("SELECT id, email, role FROM users WHERE LOWER(email) = ?")
            .bind(&norm)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.map(|r| {
            use sqlx::Row;
            (
                r.get::<i64, _>("id"),
                r.get::<String, _>("email"),
                r.get::<String, _>("role"),
            )
        }))
    }

    /// Create an SSO-provisioned account with an **unguessable** password
    /// placeholder: bcrypt over a fresh random 2x-uuid-v4 string (128+ hex
    /// chars), so no human or IdP can ever set or guess a password that
    /// `verify_login` would accept (ROADMAP criterion 7, T-17-13). The INSERT
    /// mirrors [`Store::create_user`] including the default plan-group
    /// auto-join; the role is hard-pinned to `reader` (D-04, T-17-12) —
    /// provisioning is the only caller. `email` must be pre-normalized
    /// lowercase (D-12: provisioned emails are STORED lowercase).
    pub async fn create_user_without_password(
        &self,
        email: &str,
        role: &str,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            role == "reader",
            "SSO provisioning is reader-only, got {role}"
        );
        let placeholder = format!("{}{}", uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
        let hash = bcrypt::hash(&placeholder, bcrypt::DEFAULT_COST)?;
        sqlx::query("INSERT INTO users (email, password_hash, role) VALUES (?, ?, ?)")
            .bind(email)
            .bind(hash)
            .bind(role)
            .execute(&self.pool)
            .await?;
        // Same `free` plan-group auto-join as create_user (REQ-GRP-006/007);
        // a no-op when the builtin groups don't exist (bare test stores).
        sqlx::query(
            "INSERT INTO group_members (group_id, user_id)
             SELECT g.id, u.id FROM groups g, users u
             WHERE g.name = 'free' AND u.email = ?
             ON CONFLICT DO NOTHING",
        )
        .bind(email)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    // ─── Vault changes log (Phase 13, REQ-CHG-001) ───────────────────────

    /// Record one vault file change. Callers treat this as best-effort:
    /// errors must be logged and swallowed, never propagated into a response
    /// (D-04). `kind` is 'added', 'modified' or 'removed' (CHECK-enforced by
    /// migration 0010, D-08); all rows of one refresh share one `event_id`.
    /// `actor` is the acting user's email ('' when unknown, D-06); `forced`
    /// marks an explicit force-overwrite (D-05, recorded as `modified`).
    pub async fn log_vault_change(
        &self,
        slug: &str,
        event_id: &str,
        kind: &str,
        path: &str,
        actor: &str,
        forced: bool,
    ) -> anyhow::Result<()> {
        sqlx::query(
            "INSERT INTO vault_changes (vault_slug, event_id, kind, path, actor, forced) \
             VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(slug)
        .bind(event_id)
        .bind(kind)
        .bind(path)
        .bind(actor)
        .bind(forced as i64)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Per-path change history for the conflict page's who/when links (D-07):
    /// rows touching exactly `path` in `slug`, newest first, capped at
    /// `limit`. Returns `(ts, kind, actor, event_id, forced)`.
    pub async fn vault_changes_for_path(
        &self,
        slug: &str,
        path: &str,
        limit: i64,
    ) -> anyhow::Result<Vec<(String, String, String, String, i64)>> {
        Ok(sqlx::query_as(
            "SELECT ts, kind, actor, event_id, forced FROM vault_changes \
             WHERE vault_slug = ? AND path = ? ORDER BY ts DESC, id DESC LIMIT ?",
        )
        .bind(slug)
        .bind(path)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?)
    }

    /// Latest change rows for a vault, newest first: at most `max_events`
    /// distinct events (grouped by event_id, newest event first) capped at
    /// `max_rows` flat rows (D-06's ~5 events / 30 rows), restricted to the
    /// last `days` days (Phase 19 D-06 groundwork — same bound-modifier rule
    /// as the stats queries). Grouping per event happens in the caller, not
    /// in SQL. Returns `(event_id, ts, kind, path)`.
    pub async fn recent_vault_changes(
        &self,
        slug: &str,
        max_events: i64,
        max_rows: i64,
        days: i64,
    ) -> anyhow::Result<Vec<(String, String, String, String)>> {
        let modifier = format!("-{days} days");
        Ok(sqlx::query_as(
            "SELECT event_id, ts, kind, path FROM vault_changes \
             WHERE vault_slug = ? AND ts >= datetime('now', ?) AND event_id IN (\
                 SELECT event_id FROM vault_changes WHERE vault_slug = ? \
                 AND ts >= datetime('now', ?) \
                 GROUP BY event_id ORDER BY MAX(ts) DESC, MAX(id) DESC LIMIT ?) \
             ORDER BY ts DESC, id DESC LIMIT ?",
        )
        .bind(slug)
        .bind(&modifier)
        .bind(slug)
        .bind(&modifier)
        .bind(max_events)
        .bind(max_rows)
        .fetch_all(&self.pool)
        .await?)
    }

    /// 90-day retention sweep (D-05, REQ-CHG-001): delete rows older than 90
    /// days, return the deleted count. Called once at boot from `main::serve`,
    /// right after `prune_access_log`.
    pub async fn prune_vault_changes(&self) -> anyhow::Result<u64> {
        let r = sqlx::query("DELETE FROM vault_changes WHERE ts < datetime('now', '-90 days')")
            .execute(&self.pool)
            .await?;
        Ok(r.rows_affected())
    }

    fn unix_now(&self) -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock after epoch")
            .as_secs()
    }

    // ─── API tokens (Phase 10, PLAN 10-01) ───────────────────────────────

    /// Create a named API token for `user_id`. Returns `(id, plaintext)` —
    /// the plaintext is the ONLY copy (sha256 hex is what lands in the DB),
    /// same convention as invitations/reset_tokens.
    pub async fn create_api_token(
        &self,
        user_id: i64,
        name: &str,
    ) -> anyhow::Result<(i64, String)> {
        use sha2::{Digest, Sha256};
        let plain = format!("mn_{}", uuid::Uuid::new_v4().simple());
        let mut h = Sha256::new();
        h.update(plain.as_bytes());
        let hash = hex::encode(h.finalize());
        let (id,): (i64,) = sqlx::query_as(
            "INSERT INTO api_tokens(user_id, name, token_hash, created_at) VALUES (?, ?, ?, ?) RETURNING id",
        )
        .bind(user_id)
        .bind(name)
        .bind(&hash)
        .bind(self.unix_now() as i64)
        .fetch_one(&self.pool)
        .await?;
        Ok((id, plain))
    }

    /// The user's tokens, newest first — never exposes the hash.
    pub async fn list_api_tokens(&self, user_id: i64) -> anyhow::Result<Vec<ApiToken>> {
        let rows: Vec<(i64, String, i64, Option<i64>)> = sqlx::query_as(
            "SELECT id, name, created_at, last_used_at FROM api_tokens WHERE user_id = ? ORDER BY created_at DESC, id DESC",
        )
        .bind(user_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(|(id, name, created_at, last_used_at)| ApiToken {
                id,
                name,
                created_at,
                last_used_at,
            })
            .collect())
    }

    /// The user id behind an email (claims carry the email, tokens key on id).
    pub async fn user_id_for(&self, email: &str) -> anyhow::Result<Option<i64>> {
        let row: Option<(i64,)> = sqlx::query_as("SELECT id FROM users WHERE email = ?")
            .bind(email)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.map(|(id,)| id))
    }

    /// Revoke one of the user's own tokens. `false` if the id is unknown OR
    /// belongs to another user (no cross-user revoke).
    pub async fn revoke_api_token(&self, user_id: i64, id: i64) -> anyhow::Result<bool> {
        let res = sqlx::query("DELETE FROM api_tokens WHERE id = ? AND user_id = ?")
            .bind(id)
            .bind(user_id)
            .execute(&self.pool)
            .await?;
        Ok(res.rows_affected() == 1)
    }

    /// Resolve a plaintext bearer token to its user, stamping `last_used_at`.
    /// `None` for unknown/revoked tokens.
    pub async fn user_for_api_token(&self, plain: &str) -> anyhow::Result<Option<User>> {
        use sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        h.update(plain.as_bytes());
        let hash = hex::encode(h.finalize());
        let row: Option<(i64, i64)> =
            sqlx::query_as("SELECT id, user_id FROM api_tokens WHERE token_hash = ?")
                .bind(&hash)
                .fetch_optional(&self.pool)
                .await?;
        let Some((token_id, user_id)) = row else {
            return Ok(None);
        };
        let now = self.unix_now() as i64;
        sqlx::query("UPDATE api_tokens SET last_used_at = ? WHERE id = ?")
            .bind(now)
            .bind(token_id)
            .execute(&self.pool)
            .await?;
        let user = sqlx::query_as::<_, (i64, String, String, Option<String>)>(
            "SELECT id, email, role, display_name FROM users WHERE id = ?",
        )
        .bind(user_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(user.map(|(id, email, role, display_name)| User {
            id,
            email,
            role,
            display_name,
        }))
    }

    /// Read the branding singleton. `None` when no row exists yet — that
    /// absence is the "no branding" state (migration 0017 is retrocompatible).
    pub async fn get_site_branding(&self) -> anyhow::Result<Option<SiteBranding>> {
        type BrandingRow = (
            Option<Vec<u8>>,
            Option<String>,
            String,
            Option<String>,
            Option<String>,
            Option<String>,
            String,
            String,
            i64,
        );
        let row: Option<BrandingRow> = sqlx::query_as(
            "SELECT logo_data, logo_mime, logo_position, background_color, \
             foreground_color, accent_color, site_name, site_language, revision \
             FROM site_branding WHERE id = 1",
        )
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(
            |(
                logo_data,
                logo_mime,
                logo_position,
                background_color,
                foreground_color,
                accent_color,
                site_name,
                site_language,
                revision,
            )| {
                SiteBranding {
                    revision,
                    site_name,
                    site_language,
                    logo_data,
                    logo_mime,
                    logo_position,
                    background_color,
                    foreground_color,
                    accent_color,
                }
            },
        ))
    }

    /// UPSERT the branding singleton (id = 1). Every field is bound, so a
    /// `None` logo clears the BLOB; the table CHECK requires `logo_data` and
    /// `logo_mime` to be both NULL or both set.
    pub async fn save_site_branding(&self, branding: &SiteBranding) -> anyhow::Result<()> {
        sqlx::query(
            "INSERT INTO site_branding \
             (id, logo_data, logo_mime, logo_position, background_color, \
             foreground_color, accent_color, site_name, site_language, revision) \
             VALUES (1, ?, ?, ?, ?, ?, ?, ?, ?, 1) \
             ON CONFLICT(id) DO UPDATE SET \
             logo_data = excluded.logo_data, \
             logo_mime = excluded.logo_mime, \
             logo_position = excluded.logo_position, \
             background_color = excluded.background_color, \
             foreground_color = excluded.foreground_color, \
             accent_color = excluded.accent_color, \
             site_name = excluded.site_name, \
             site_language = excluded.site_language, \
             revision = site_branding.revision + 1",
        )
        .bind(&branding.logo_data)
        .bind(&branding.logo_mime)
        .bind(&branding.logo_position)
        .bind(&branding.background_color)
        .bind(&branding.foreground_color)
        .bind(&branding.accent_color)
        .bind(&branding.site_name)
        .bind(&branding.site_language)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Atomically save only if the singleton still has the expected revision.
    /// Revision zero also represents a singleton that has not been created.
    pub async fn save_site_branding_if_revision(
        &self,
        branding: &SiteBranding,
        expected: i64,
    ) -> anyhow::Result<bool> {
        let result = sqlx::query(
            "INSERT INTO site_branding \
             (id, logo_data, logo_mime, logo_position, background_color, \
              foreground_color, accent_color, site_name, site_language, revision) \
             SELECT 1, ?, ?, ?, ?, ?, ?, ?, ?, 1 \
             WHERE ? = 0 OR EXISTS (SELECT 1 FROM site_branding WHERE id = 1) \
             ON CONFLICT(id) DO UPDATE SET \
             logo_data = excluded.logo_data, logo_mime = excluded.logo_mime, \
             logo_position = excluded.logo_position, \
             background_color = excluded.background_color, \
             foreground_color = excluded.foreground_color, \
             accent_color = excluded.accent_color, site_name = excluded.site_name, \
             site_language = excluded.site_language, revision = site_branding.revision + 1 \
             WHERE site_branding.revision = ?",
        )
        .bind(&branding.logo_data)
        .bind(&branding.logo_mime)
        .bind(&branding.logo_position)
        .bind(&branding.background_color)
        .bind(&branding.foreground_color)
        .bind(&branding.accent_color)
        .bind(&branding.site_name)
        .bind(&branding.site_language)
        .bind(expected)
        .bind(expected)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() == 1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn store() -> Store {
        Store::connect_memory().await.expect("memory store")
    }

    #[tokio::test]
    async fn migrations_create_tables() {
        let s = store().await;
        // Both migrations ran: querying the tables succeeds.
        let _: Vec<(i64,)> = sqlx::query_as("SELECT id FROM users")
            .fetch_all(&s.pool)
            .await
            .unwrap();
        let _: Vec<(i64,)> = sqlx::query_as("SELECT id FROM vaults")
            .fetch_all(&s.pool)
            .await
            .unwrap();
        let _: Vec<(i64,)> = sqlx::query_as("SELECT vault_id, user_id FROM vault_acl")
            .fetch_all(&s.pool)
            .await
            .unwrap();
        let _: Vec<(i64,)> = sqlx::query_as("SELECT id FROM invitations")
            .fetch_all(&s.pool)
            .await
            .unwrap();
        let _: Vec<(i64,)> = sqlx::query_as("SELECT id FROM reset_tokens")
            .fetch_all(&s.pool)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn site_branding_roundtrip_via_store_methods() {
        let s = store().await;
        // Empty state = absence of a row.
        assert!(s.get_site_branding().await.unwrap().is_none());

        let branding = SiteBranding {
            revision: 0,
            site_name: "MoriNet Tests".to_string(),
            site_language: "en".to_string(),
            logo_data: Some(vec![0x89, 0x50, 0x4E, 0x47, 0x00, 0xFF]),
            logo_mime: Some("image/png".to_string()),
            logo_position: "right".to_string(),
            background_color: Some("#0b0f14".to_string()),
            foreground_color: None,
            accent_color: Some("#ffb000".to_string()),
        };
        s.save_site_branding(&branding).await.unwrap();

        let loaded = s
            .get_site_branding()
            .await
            .unwrap()
            .expect("branding row after save");
        assert_eq!(loaded.site_name, "MoriNet Tests");
        assert_eq!(loaded.logo_data, branding.logo_data);
        assert_eq!(loaded.logo_mime, branding.logo_mime);
        assert_eq!(loaded.logo_position, "right");
        assert_eq!(loaded.background_color.as_deref(), Some("#0b0f14"));
        assert_eq!(loaded.foreground_color, None);
        assert_eq!(loaded.accent_color.as_deref(), Some("#ffb000"));

        // UPSERT singleton: a second save updates the same row (id = 1) and
        // preserves the BLOB when only a color changes.
        let recolored = SiteBranding {
            accent_color: Some("#00c853".to_string()),
            ..loaded.clone()
        };
        s.save_site_branding(&recolored).await.unwrap();
        let again = s
            .get_site_branding()
            .await
            .unwrap()
            .expect("branding row after re-save");
        assert_eq!(again.logo_data, branding.logo_data);
        assert_eq!(again.accent_color.as_deref(), Some("#00c853"));
        assert_eq!(again.site_name, "MoriNet Tests", "UPSERT keeps site_name");
        let (count,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM site_branding")
            .fetch_one(&s.pool)
            .await
            .unwrap();
        assert_eq!(count, 1, "singleton row must not duplicate");

        // Nullable logo: both NULL satisfies the table CHECK and roundtrips.
        let no_logo = SiteBranding {
            revision: 0,
            site_name: "MoriNet".to_string(),
            site_language: "en".to_string(),
            logo_data: None,
            logo_mime: None,
            logo_position: "left".to_string(),
            background_color: None,
            foreground_color: None,
            accent_color: None,
        };
        s.save_site_branding(&no_logo).await.unwrap();
        let cleared = s
            .get_site_branding()
            .await
            .unwrap()
            .expect("branding row after clearing logo");
        assert_eq!(cleared.logo_data, None);
        assert_eq!(cleared.logo_mime, None);
        assert_eq!(cleared.logo_position, "left");
    }

    #[tokio::test]
    async fn invitation_is_valid_until_consumed() {
        let s = store().await;
        s.create_invitation("hash-abc", "invited@x.fr", "reader", 86_400)
            .await
            .unwrap();
        let (email, role) = s
            .validate_invitation("hash-abc")
            .await
            .unwrap()
            .expect("fresh invitation is valid");
        assert_eq!(email, "invited@x.fr");
        assert_eq!(role, "reader");
    }

    #[tokio::test]
    async fn unknown_or_expired_invitation_is_rejected() {
        let s = store().await;
        // Never issued.
        assert!(s.validate_invitation("nope").await.unwrap().is_none());
        // Issued with a zero TTL → expires at the instant it was created.
        s.create_invitation("hash-expired", "late@x.fr", "reader", 0)
            .await
            .unwrap();
        assert!(
            s.validate_invitation("hash-expired")
                .await
                .unwrap()
                .is_none(),
            "expired invitation must not validate"
        );
    }

    #[tokio::test]
    async fn consuming_an_invitation_creates_the_user_with_its_role() {
        let s = store().await;
        s.create_invitation("hash-use", "newbie@x.fr", "reader", 86_400)
            .await
            .unwrap();
        let email = s
            .consume_invitation("hash-use", "Ch0osen!pw")
            .await
            .unwrap()
            .expect("invitation consumes");
        assert_eq!(email, "newbie@x.fr");
        assert_eq!(
            s.role_for("newbie@x.fr").await.unwrap().as_deref(),
            Some("reader")
        );
        // The chosen password works.
        assert!(s
            .verify_login("newbie@x.fr", "Ch0osen!pw")
            .await
            .unwrap()
            .is_some());
    }

    #[tokio::test]
    async fn invitation_is_single_use() {
        let s = store().await;
        s.create_invitation("hash-1x", "once@x.fr", "reader", 86_400)
            .await
            .unwrap();
        assert!(s
            .consume_invitation("hash-1x", "pw1")
            .await
            .unwrap()
            .is_some());
        // Second attempt: no user creation, no error — just refused.
        assert!(s
            .consume_invitation("hash-1x", "pw2")
            .await
            .unwrap()
            .is_none());
        let users = s.list_users().await.unwrap();
        assert_eq!(
            users.len(),
            1,
            "a replayed invitation must not create a second user"
        );
        // The password from the FIRST consumption stands.
        assert!(s.verify_login("once@x.fr", "pw1").await.unwrap().is_some());
        assert!(s.verify_login("once@x.fr", "pw2").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn invitation_plaintext_token_is_never_stored() {
        let s = store().await;
        s.create_invitation("sha256-of-the-secret", "invited@x.fr", "reader", 86_400)
            .await
            .unwrap();
        let stored: Vec<(String,)> = sqlx::query_as("SELECT token_hash FROM invitations")
            .fetch_all(&s.pool)
            .await
            .unwrap();
        assert_eq!(stored, vec![("sha256-of-the-secret".to_string(),)]);
    }

    #[tokio::test]
    async fn reset_token_is_valid_and_resolves_its_user() {
        let s = store().await;
        s.create_user("reset@x.fr", "old-pw", "reader")
            .await
            .unwrap();
        s.create_reset_token("hash-rst", "reset@x.fr", 3600)
            .await
            .unwrap();
        let user_id = s
            .validate_reset_token("hash-rst")
            .await
            .unwrap()
            .expect("fresh reset token is valid");
        let expected_id = s
            .list_users()
            .await
            .unwrap()
            .into_iter()
            .find(|u| u.email == "reset@x.fr")
            .expect("user exists")
            .id;
        assert_eq!(user_id, expected_id);
    }

    #[tokio::test]
    async fn unknown_email_gets_no_reset_token() {
        let s = store().await;
        // Asking for a reset on an unknown address must be a silent no-op,
        // never an error and never a stored token (no account enumeration).
        s.create_reset_token("hash-ghost", "ghost@x.fr", 3600)
            .await
            .expect("unknown email does not error");
        assert!(s
            .validate_reset_token("hash-ghost")
            .await
            .unwrap()
            .is_none());
        let count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM reset_tokens")
            .fetch_one(&s.pool)
            .await
            .unwrap();
        assert_eq!(count.0, 0, "no token row must exist for an unknown email");
    }

    #[tokio::test]
    async fn unknown_or_expired_reset_token_is_rejected() {
        let s = store().await;
        s.create_user("reset@x.fr", "old-pw", "reader")
            .await
            .unwrap();
        assert!(s.validate_reset_token("nope").await.unwrap().is_none());
        s.create_reset_token("hash-rst-exp", "reset@x.fr", 0)
            .await
            .unwrap();
        assert!(
            s.validate_reset_token("hash-rst-exp")
                .await
                .unwrap()
                .is_none(),
            "expired reset token must not validate"
        );
    }

    #[tokio::test]
    async fn consuming_a_reset_token_replaces_the_password() {
        let s = store().await;
        s.create_user("reset@x.fr", "old-pw", "reader")
            .await
            .unwrap();
        s.create_reset_token("hash-rst-use", "reset@x.fr", 3600)
            .await
            .unwrap();
        let user_id = s
            .consume_reset_token("hash-rst-use", "N3w!pw")
            .await
            .unwrap()
            .expect("reset consumes");
        assert!(user_id > 0);
        // New password works, old one is dead.
        assert!(s
            .verify_login("reset@x.fr", "N3w!pw")
            .await
            .unwrap()
            .is_some());
        assert!(s
            .verify_login("reset@x.fr", "old-pw")
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn reset_token_is_single_use() {
        let s = store().await;
        s.create_user("reset@x.fr", "old-pw", "reader")
            .await
            .unwrap();
        s.create_reset_token("hash-rst-1x", "reset@x.fr", 3600)
            .await
            .unwrap();
        assert!(s
            .consume_reset_token("hash-rst-1x", "first-pw")
            .await
            .unwrap()
            .is_some());
        // Replay refused: the first password stands, the replayed one is ignored.
        assert!(s
            .consume_reset_token("hash-rst-1x", "attacker-pw")
            .await
            .unwrap()
            .is_none());
        assert!(s
            .verify_login("reset@x.fr", "first-pw")
            .await
            .unwrap()
            .is_some());
        assert!(s
            .verify_login("reset@x.fr", "attacker-pw")
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn ensure_admin_is_idempotent() {
        let s = store().await;
        s.ensure_admin("admin@x.fr", "pw1").await.unwrap();
        s.ensure_admin("admin@x.fr", "pw1").await.unwrap();
        let count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM users")
            .fetch_one(&s.pool)
            .await
            .unwrap();
        assert_eq!(count.0, 1);
    }

    #[tokio::test]
    async fn verify_login_checks_bcrypt_password() {
        let s = store().await;
        s.ensure_admin("admin@x.fr", "S3cret!").await.unwrap();
        let user = s
            .verify_login("admin@x.fr", "S3cret!")
            .await
            .unwrap()
            .expect("valid login");
        assert_eq!(user.role, "admin");
        assert!(s
            .verify_login("admin@x.fr", "WRONG")
            .await
            .unwrap()
            .is_none());
        assert!(s
            .verify_login("ghost@x.fr", "S3cret!")
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn admin_sees_all_vaults() {
        let s = store().await;
        s.ensure_admin("admin@x.fr", "pw").await.unwrap();
        s.seed_vault("demo", "Demo", Path::new("/tmp/demo-book"))
            .await
            .unwrap();
        s.seed_vault("second", "Second", Path::new("/tmp/second-book"))
            .await
            .unwrap();
        let vaults = s.list_vaults_for("admin@x.fr").await.unwrap();
        assert_eq!(vaults.len(), 2);
        assert_eq!(vaults[0].slug, "demo");
    }

    #[tokio::test]
    async fn reader_sees_only_acl_granted_vaults() {
        let s = store().await;
        s.ensure_admin("admin@x.fr", "pw").await.unwrap();
        s.seed_vault("demo", "Demo", Path::new("/tmp/demo-book"))
            .await
            .unwrap();
        s.create_user("reader@x.fr", "pw", "reader").await.unwrap();

        // No ACL yet → nothing visible, access denied.
        assert!(s.list_vaults_for("reader@x.fr").await.unwrap().is_empty());
        assert!(!s.acl_allows("reader@x.fr", "demo").await.unwrap());

        // Grant ACL → visible + allowed.
        s.grant_acl("reader@x.fr", "demo").await.unwrap();
        let vaults = s.list_vaults_for("reader@x.fr").await.unwrap();
        assert_eq!(vaults.len(), 1);
        assert_eq!(vaults[0].slug, "demo");
        assert!(s.acl_allows("reader@x.fr", "demo").await.unwrap());
    }

    #[tokio::test]
    async fn unknown_user_is_denied() {
        let s = store().await;
        s.seed_vault("demo", "Demo", Path::new("/tmp/demo-book"))
            .await
            .unwrap();
        assert!(!s.acl_allows("nobody@x.fr", "demo").await.unwrap());
        assert!(s.list_vaults_for("nobody@x.fr").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn seed_vault_updates_changed_path() {
        let s = store().await;
        s.seed_vault("demo", "Demo", Path::new("/tmp/old"))
            .await
            .unwrap();
        s.seed_vault("demo", "Demo v2", Path::new("/tmp/new"))
            .await
            .unwrap();
        let vaults = s.list_all_vaults().await.unwrap();
        assert_eq!(vaults.len(), 1);
        assert_eq!(vaults[0].book_path, "/tmp/new");
        assert_eq!(vaults[0].name, "Demo v2");
    }

    // ---------- Phase 10.1 / PLAN 10.1-01 Task 1: migration 0008 shape ----------

    #[tokio::test]
    async fn shares_stats_migration_shape() {
        let s = store().await;
        s.seed_vault("shape", "Shape", Path::new("/tmp/shape/book"))
            .await
            .unwrap();
        // New vaults columns: allow_reshare defaults to 0, last_refreshed_at
        // is stamped by seed_vault.
        let (allow, refreshed): (i64, Option<String>) = sqlx::query_as(
            "SELECT allow_reshare, last_refreshed_at FROM vaults WHERE slug = 'shape'",
        )
        .fetch_one(&s.pool)
        .await
        .unwrap();
        assert_eq!(allow, 0, "allow_reshare defaults to 0");
        assert!(refreshed.is_some(), "seed_vault stamps last_refreshed_at");
        // Both new tables exist and are queryable.
        let _: Vec<(i64,)> = sqlx::query_as("SELECT vault_id FROM vault_shares")
            .fetch_all(&s.pool)
            .await
            .unwrap();
        let _: Vec<(i64,)> = sqlx::query_as("SELECT id FROM access_log")
            .fetch_all(&s.pool)
            .await
            .unwrap();
    }

    // ---------- Phase 12 / PLAN 12-02 Task 1: migration 0009 shape ----------

    #[tokio::test]
    async fn display_options_migration_shape() {
        let s = store().await;
        s.seed_vault("dispshape", "DispShape", Path::new("/tmp/dispshape/book"))
            .await
            .unwrap();
        // New vaults columns: keep_page_numbers defaults to 0, theme defaults
        // to '' (mdBook default/auto behavior).
        let (keep, theme): (i64, String) =
            sqlx::query_as("SELECT keep_page_numbers, theme FROM vaults WHERE slug = 'dispshape'")
                .fetch_one(&s.pool)
                .await
                .unwrap();
        assert_eq!(keep, 0, "keep_page_numbers defaults to 0");
        assert_eq!(theme, "", "theme defaults to '' (auto)");
    }

    #[tokio::test]
    async fn keep_page_numbers_roundtrip() {
        let s = store().await;
        s.seed_vault("keepnum", "KeepNum", Path::new("/tmp/keepnum/book"))
            .await
            .unwrap();
        assert!(
            !s.keep_page_numbers("keepnum").await.unwrap(),
            "defaults to false"
        );
        s.set_keep_page_numbers("keepnum", true).await.unwrap();
        assert!(s.keep_page_numbers("keepnum").await.unwrap());
        // A vault seeded in a fresh store still defaults to false.
        let s2 = store().await;
        s2.seed_vault("keepnum2", "KeepNum2", Path::new("/tmp/keepnum2/book"))
            .await
            .unwrap();
        assert!(!s2.keep_page_numbers("keepnum2").await.unwrap());
    }

    #[tokio::test]
    async fn theme_roundtrip() {
        let s = store().await;
        s.seed_vault("themert", "ThemeRt", Path::new("/tmp/themert/book"))
            .await
            .unwrap();
        assert_eq!(s.theme("themert").await.unwrap(), "", "default is ''");
        s.set_theme("themert", "coal").await.unwrap();
        assert_eq!(s.theme("themert").await.unwrap(), "coal");
    }

    #[tokio::test]
    async fn vault_shares_rejects_bad_role_and_duplicate_pair() {
        let s = store().await;
        s.seed_vault("v", "V", Path::new("/tmp/v/book"))
            .await
            .unwrap();
        let bad = sqlx::query(
            "INSERT INTO vault_shares (vault_id, email, role) \
             SELECT id, 'a@x.fr', 'admin' FROM vaults WHERE slug = 'v'",
        )
        .execute(&s.pool)
        .await;
        assert!(bad.is_err(), "role CHECK must reject 'admin'");
        sqlx::query(
            "INSERT INTO vault_shares (vault_id, email, role) \
             SELECT id, 'a@x.fr', 'reader' FROM vaults WHERE slug = 'v'",
        )
        .execute(&s.pool)
        .await
        .unwrap();
        let dup = sqlx::query(
            "INSERT INTO vault_shares (vault_id, email, role) \
             SELECT id, 'a@x.fr', 'writer' FROM vaults WHERE slug = 'v'",
        )
        .execute(&s.pool)
        .await;
        assert!(dup.is_err(), "duplicate (vault_id, email) must be rejected");
    }

    #[tokio::test]
    async fn access_log_rejects_bad_source() {
        // Phase 19 (D-07): vocabulary is now web|mcp|api
        let s = store().await;
        let bad = sqlx::query(
            "INSERT INTO access_log (vault_slug, email, source, path) \
             VALUES ('v', 'a@x.fr', 'ftp', '/x')",
        )
        .execute(&s.pool)
        .await;
        assert!(bad.is_err(), "source CHECK must reject 'ftp'");
        sqlx::query(
            "INSERT INTO access_log (vault_slug, email, source, path) \
             VALUES ('v', 'a@x.fr', 'web', '/x')",
        )
        .execute(&s.pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO access_log (vault_slug, email, source, path) \
             VALUES ('v', 'a@x.fr', 'mcp', '/y')",
        )
        .execute(&s.pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO access_log (vault_slug, email, source, path) \
             VALUES ('v', 'a@x.fr', 'api', '/z')",
        )
        .execute(&s.pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn delete_vault_cascades_share_rows() {
        let s = store().await;
        s.seed_vault("gone", "Gone", Path::new("/tmp/gone/book"))
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO vault_shares (vault_id, email, role) \
             SELECT id, 'a@x.fr', 'reader' FROM vaults WHERE slug = 'gone'",
        )
        .execute(&s.pool)
        .await
        .unwrap();
        s.delete_vault("gone").await.unwrap();
        let (n,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM vault_shares")
            .fetch_one(&s.pool)
            .await
            .unwrap();
        assert_eq!(n, 0, "vault_shares rows cascade with the vault");
    }

    #[tokio::test]
    async fn seed_vault_stamps_last_refreshed_at() {
        let s = store().await;
        s.seed_vault("stamp", "Stamp", Path::new("/tmp/stamp/book"))
            .await
            .unwrap();
        let (t1,): (Option<String>,) =
            sqlx::query_as("SELECT last_refreshed_at FROM vaults WHERE slug = 'stamp'")
                .fetch_one(&s.pool)
                .await
                .unwrap();
        let t1 = t1.expect("stamped on insert");
        // Same path again: the no-op branch must not restamp (idempotent).
        s.seed_vault("stamp", "Stamp", Path::new("/tmp/stamp/book"))
            .await
            .unwrap();
        let (t2,): (String,) =
            sqlx::query_as("SELECT last_refreshed_at FROM vaults WHERE slug = 'stamp'")
                .fetch_one(&s.pool)
                .await
                .unwrap();
        assert_eq!(t1, t2, "unchanged path must not restamp");
        // Changed path: the UPDATE branch restamps.
        sqlx::query(
            "UPDATE vaults SET last_refreshed_at = '2000-01-01 00:00:00' WHERE slug = 'stamp'",
        )
        .execute(&s.pool)
        .await
        .unwrap();
        s.seed_vault("stamp", "Stamp", Path::new("/tmp/stamp/other"))
            .await
            .unwrap();
        let (t3,): (String,) =
            sqlx::query_as("SELECT last_refreshed_at FROM vaults WHERE slug = 'stamp'")
                .fetch_one(&s.pool)
                .await
                .unwrap();
        assert_ne!(t3, "2000-01-01 00:00:00", "changed path must restamp");
    }
}

#[cfg(test)]
mod access_tests {
    use super::*;

    /// Each store is in-memory, so one per test is enough — the `name` is only
    /// documentation of which fixture a test uses.
    async fn st(_name: &str) -> Store {
        Store::connect_memory().await.expect("store")
    }

    #[tokio::test]
    async fn existing_vaults_become_global_after_migration() {
        // A vault created by the legacy path has no owner and is global, so
        // nothing that worked before the migration stops working.
        let s = st("legacy").await;
        s.ensure_admin("admin@x.fr", "pw").await.unwrap();
        s.seed_vault("legacy", "Legacy", Path::new("/tmp/legacy/book"))
            .await
            .unwrap();
        let (scope, owner): (String, Option<i64>) =
            sqlx::query_as("SELECT scope, owner_id FROM vaults WHERE slug = 'legacy'")
                .fetch_one(&s.pool)
                .await
                .unwrap();
        assert_eq!(scope, "global");
        assert_eq!(owner, None);
    }

    #[tokio::test]
    async fn groups_carry_members() {
        let s = st("groups").await;
        s.create_user("a@x.fr", "pw", "reader").await.unwrap();
        s.create_user("b@x.fr", "pw", "reader").await.unwrap();
        let g = s.create_group("Team").await.unwrap();
        assert!(s.add_group_member(g, "a@x.fr").await.unwrap());
        // Adding an unknown user is refused rather than silently ignored.
        assert!(!s.add_group_member(g, "ghost@x.fr").await.unwrap());
        assert_eq!(s.group_members(g).await.unwrap(), vec!["a@x.fr"]);
        assert!(s.remove_group_member(g, "a@x.fr").await.unwrap());
        assert!(s.group_members(g).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn deleting_a_group_cascades_its_memberships() {
        let s = st("cascade").await;
        s.create_user("a@x.fr", "pw", "reader").await.unwrap();
        let g = s.create_group("Temp").await.unwrap();
        s.add_group_member(g, "a@x.fr").await.unwrap();
        s.delete_group(g).await.unwrap();
        assert!(s.group_members(g).await.unwrap().is_empty());
        assert!(s.list_groups().await.unwrap().is_empty());
    }

    // ---------- personal vault quota (REQ-GRP-005..008, REQ-VLT-008) ----------

    #[tokio::test]
    async fn personal_vault_delete_is_owner_only_and_releases_the_quota() {
        // Without a delete, a `free` member could exhaust their 2 slots for
        // life. Deleting is owner-only: another user (even an admin-ish
        // sibling owner) cannot drop someone else's vault.
        let s = st("pv-delete").await;
        s.create_user("a@x.fr", "pw", "reader").await.unwrap();
        s.create_user("b@x.fr", "pw", "reader").await.unwrap();
        let g = s.create_group("free").await.unwrap();
        s.set_group_limit(g, Some(2)).await.unwrap();
        s.add_group_member(g, "a@x.fr").await.unwrap();
        s.add_group_member(g, "b@x.fr").await.unwrap();
        s.create_personal_vault("a@x.fr", "v1", "V1", Path::new("/tmp/d1/book"))
            .await
            .unwrap();
        s.create_personal_vault("a@x.fr", "v2", "V2", Path::new("/tmp/d2/book"))
            .await
            .unwrap();
        // Quota full: a third is refused.
        assert!(s
            .create_personal_vault("a@x.fr", "v3", "V3", Path::new("/tmp/d3/book"))
            .await
            .is_err());
        // B cannot delete A's vault.
        assert!(!s.delete_personal_vault("b@x.fr", "v1").await.unwrap());
        assert_eq!(s.count_personal_vaults("a@x.fr").await.unwrap(), 2);
        // A deletes v1 → the slot is free again.
        assert!(s.delete_personal_vault("a@x.fr", "v1").await.unwrap());
        assert_eq!(s.count_personal_vaults("a@x.fr").await.unwrap(), 1);
        s.create_personal_vault("a@x.fr", "v3", "V3", Path::new("/tmp/d3/book"))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn vault_source_roundtrips() {
        // A loaded vault remembers where it came from so it can be refreshed.
        let s = st("pv-source").await;
        s.create_user("a@x.fr", "pw", "reader").await.unwrap();
        s.create_personal_vault("a@x.fr", "v1", "V1", Path::new("/tmp/s1/book"))
            .await
            .unwrap();
        assert_eq!(s.vault_source("v1").await.unwrap(), None);
        s.set_vault_source("v1", "https://github.com/lejeunecedric/B3Wiki")
            .await
            .unwrap();
        assert_eq!(
            s.vault_source("v1").await.unwrap().as_deref(),
            Some("https://github.com/lejeunecedric/B3Wiki")
        );
    }

    #[tokio::test]
    async fn group_limit_caps_personal_vault_creation() {
        // REQ-VLT-008: a member of `free` (limit 2) creates 2 personal vaults,
        // the 3rd is refused with a clear error.
        let s = st("quota-cap").await;
        s.create_user("demo@x.fr", "pw", "reader").await.unwrap();
        let g = s.create_group("free").await.unwrap();
        s.set_group_limit(g, Some(2)).await.unwrap();
        s.add_group_member(g, "demo@x.fr").await.unwrap();
        s.create_personal_vault("demo@x.fr", "v1", "V1", Path::new("/tmp/q1/book"))
            .await
            .unwrap();
        s.create_personal_vault("demo@x.fr", "v2", "V2", Path::new("/tmp/q2/book"))
            .await
            .unwrap();
        let err = s
            .create_personal_vault("demo@x.fr", "v3", "V3", Path::new("/tmp/q3/book"))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("limit"), "clear error: {err}");
        assert_eq!(s.count_personal_vaults("demo@x.fr").await.unwrap(), 2);
    }

    #[tokio::test]
    async fn shared_vaults_do_not_count_toward_the_quota() {
        // REQ-VLT-008: the quota counts PERSONAL vaults only — shared/global
        // ones are granted by groups and never consume a member's quota.
        let s = st("quota-shared").await;
        s.create_user("demo@x.fr", "pw", "reader").await.unwrap();
        let g = s.create_group("free").await.unwrap();
        s.set_group_limit(g, Some(1)).await.unwrap();
        s.add_group_member(g, "demo@x.fr").await.unwrap();
        s.seed_vault("shared", "Shared", Path::new("/tmp/sh/book"))
            .await
            .unwrap();
        // The shared vault above does not eat the quota: one personal still fits.
        s.create_personal_vault("demo@x.fr", "v1", "V1", Path::new("/tmp/sq1/book"))
            .await
            .unwrap();
        assert!(s
            .create_personal_vault("demo@x.fr", "v2", "V2", Path::new("/tmp/sq2/book"))
            .await
            .is_err());
    }

    #[tokio::test]
    async fn effective_limit_is_the_most_permissive_group() {
        // REQ-GRP-008: NULL (unlimited) beats any number; otherwise the max
        // across the user's groups. No group at all = no configured limit.
        let s = st("quota-effective").await;
        s.create_user("a@x.fr", "pw", "reader").await.unwrap();
        s.create_user("b@x.fr", "pw", "reader").await.unwrap();
        s.create_user("c@x.fr", "pw", "reader").await.unwrap();
        s.create_user("lone@x.fr", "pw", "reader").await.unwrap();
        let free = s.create_group("free").await.unwrap();
        s.set_group_limit(free, Some(2)).await.unwrap();
        let power = s.create_group("power").await.unwrap();
        s.set_group_limit(power, Some(5)).await.unwrap();
        let unlimited = s.create_group("unlimited").await.unwrap();
        s.add_group_member(free, "a@x.fr").await.unwrap();
        s.add_group_member(free, "b@x.fr").await.unwrap();
        s.add_group_member(power, "b@x.fr").await.unwrap();
        s.add_group_member(unlimited, "c@x.fr").await.unwrap();
        assert_eq!(
            s.effective_personal_vault_limit("a@x.fr").await.unwrap(),
            Some(2)
        );
        assert_eq!(
            s.effective_personal_vault_limit("b@x.fr").await.unwrap(),
            Some(5)
        );
        assert_eq!(
            s.effective_personal_vault_limit("c@x.fr").await.unwrap(),
            None
        );
        assert_eq!(
            s.effective_personal_vault_limit("lone@x.fr").await.unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn group_limit_roundtrips_through_list_groups() {
        let s = st("quota-list").await;
        let g = s.create_group("free").await.unwrap();
        s.set_group_limit(g, Some(2)).await.unwrap();
        assert_eq!(
            s.list_groups().await.unwrap(),
            vec![(g, "free".to_string(), 0, Some(2))]
        );
    }

    // ---------- builtin groups + default memberships (REQ-GRP-006/007) ----------

    #[tokio::test]
    async fn fallback_admin_appears_when_the_instance_has_no_admin() {
        // Anti-lockout: demoting the ONLY admin used to leave the instance
        // unmanageable (no /admin access at all). At boot, if no admin remains,
        // the well-known `admin`/`admin` account is created.
        let s = st("fallback-admin").await;
        s.ensure_builtin_groups().await.unwrap();
        s.create_user("demo", "demo", "reader").await.unwrap();
        s.ensure_fallback_admin().await.unwrap();
        assert_eq!(s.role_for("admin").await.unwrap().as_deref(), Some("admin"));
        assert!(
            s.verify_login("admin", "admin").await.unwrap().is_some(),
            "admin/admin must be able to log in"
        );
        assert_eq!(
            s.effective_personal_vault_limit("admin").await.unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn fallback_admin_repromotes_a_demoted_admin_account() {
        let s = st("fallback-repromote").await;
        s.ensure_builtin_groups().await.unwrap();
        s.create_user("admin", "admin", "admin").await.unwrap();
        s.set_user_role("admin", "reader").await.unwrap();
        assert_eq!(
            s.role_for("admin").await.unwrap().as_deref(),
            Some("reader")
        );
        s.ensure_fallback_admin().await.unwrap();
        assert_eq!(s.role_for("admin").await.unwrap().as_deref(), Some("admin"));
        assert_eq!(
            s.effective_personal_vault_limit("admin").await.unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn fallback_admin_leaves_a_healthy_instance_alone() {
        let s = st("fallback-noop").await;
        s.ensure_builtin_groups().await.unwrap();
        s.create_user("root@x.fr", "pw", "admin").await.unwrap();
        s.create_user("demo", "demo", "reader").await.unwrap();
        s.ensure_fallback_admin().await.unwrap();
        assert_eq!(s.role_for("demo").await.unwrap().as_deref(), Some("reader"));
        assert!(s.role_for("admin").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn switching_role_moves_the_user_to_the_right_plan() {
        // REQ-GRP-007: demoting `demo` to reader drops it out of `admin` and
        // lands it in `free` (quota 2); re-promoting grants the unlimited plan;
        // a user already placed in another group is left alone.
        let s = st("role-switch").await;
        s.ensure_builtin_groups().await.unwrap();
        s.create_user("demo@x.fr", "pw", "admin").await.unwrap();
        s.create_user("team@x.fr", "pw", "reader").await.unwrap();
        let team = s.create_group("team").await.unwrap();
        s.set_group_limit(team, Some(7)).await.unwrap();
        s.add_group_member(team, "team@x.fr").await.unwrap();

        s.set_user_role("demo@x.fr", "reader").await.unwrap();
        assert_eq!(
            s.role_for("demo@x.fr").await.unwrap().as_deref(),
            Some("reader")
        );
        assert_eq!(
            s.effective_personal_vault_limit("demo@x.fr").await.unwrap(),
            Some(2),
            "demoted user gets the free quota"
        );

        s.set_user_role("demo@x.fr", "admin").await.unwrap();
        assert_eq!(
            s.effective_personal_vault_limit("demo@x.fr").await.unwrap(),
            None
        );

        assert_eq!(
            s.effective_personal_vault_limit("team@x.fr").await.unwrap(),
            Some(7)
        );
    }

    #[tokio::test]
    async fn builtin_groups_seeded_with_default_limits() {
        // REQ-GRP-006: `free` (limit 2) and `admin` (unlimited) exist after the
        // seed, and seeding twice does not duplicate them.
        let s = st("builtin").await;
        s.ensure_builtin_groups().await.unwrap();
        s.ensure_builtin_groups().await.unwrap();
        let groups = s.list_groups().await.unwrap();
        let by_name = |n: &str| groups.iter().find(|(_, name, _, _)| name == n).cloned();
        assert_eq!(by_name("free").map(|(_, _, _, l)| l), Some(Some(2)));
        assert_eq!(by_name("admin").map(|(_, _, _, l)| l), Some(None));
        assert_eq!(groups.len(), 2);
    }

    #[tokio::test]
    async fn new_users_join_their_default_group() {
        // REQ-GRP-006/007: a reader joins `free` (quota 2), an admin joins
        // `admin` (unlimited) — as soon as the builtin groups are provisioned.
        let s = st("default-join").await;
        s.ensure_builtin_groups().await.unwrap();
        s.create_user("demo@x.fr", "pw", "reader").await.unwrap();
        s.create_user("root@x.fr", "pw", "admin").await.unwrap();
        assert_eq!(
            s.effective_personal_vault_limit("demo@x.fr").await.unwrap(),
            Some(2)
        );
        assert_eq!(
            s.effective_personal_vault_limit("root@x.fr").await.unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn groupless_users_are_swept_into_their_default_group_at_boot() {
        // REQ-GRP-007: existing accounts (e.g. `demo`) land in `free` / `admin`
        // on boot — but a user already placed in another group is left alone.
        let s = st("sweep").await;
        s.create_user("demo@x.fr", "pw", "reader").await.unwrap();
        s.create_user("root@x.fr", "pw", "admin").await.unwrap();
        s.create_user("team@x.fr", "pw", "reader").await.unwrap();
        let team = s.create_group("team").await.unwrap();
        s.set_group_limit(team, Some(7)).await.unwrap();
        s.add_group_member(team, "team@x.fr").await.unwrap();
        s.ensure_builtin_groups().await.unwrap();
        s.ensure_default_memberships().await.unwrap();
        assert_eq!(
            s.effective_personal_vault_limit("demo@x.fr").await.unwrap(),
            Some(2)
        );
        assert_eq!(
            s.effective_personal_vault_limit("root@x.fr").await.unwrap(),
            None
        );
        assert_eq!(
            s.effective_personal_vault_limit("team@x.fr").await.unwrap(),
            Some(7)
        );
    }

    #[tokio::test]
    async fn personal_vault_is_invisible_to_other_users() {
        let s = st("personal").await;
        s.ensure_admin("admin@x.fr", "pw").await.unwrap();
        s.create_user("alice@x.fr", "pw", "reader").await.unwrap();
        s.create_user("bob@x.fr", "pw", "reader").await.unwrap();
        s.create_personal_vault(
            "alice@x.fr",
            "secret",
            "Alice's notes",
            Path::new("/tmp/alice/book"),
        )
        .await
        .unwrap();

        // Alice sees it, with write.
        let alice = s.accessible_vaults("alice@x.fr").await.unwrap();
        assert_eq!(alice.len(), 1);
        assert!(alice[0].personal);
        assert_eq!(alice[0].role, "write");

        // Bob does not see it at all — not in the list, and no access even when
        // he guesses the slug (REQ-VLT-002).
        assert!(s.accessible_vaults("bob@x.fr").await.unwrap().is_empty());
        assert_eq!(
            s.access_for("bob@x.fr", "secret").await.unwrap(),
            Access::None
        );
    }

    #[tokio::test]
    async fn global_vault_is_shared_through_a_group() {
        let s = st("global").await;
        s.ensure_admin("admin@x.fr", "pw").await.unwrap();
        s.create_user("alice@x.fr", "pw", "reader").await.unwrap();
        s.create_user("bob@x.fr", "pw", "reader").await.unwrap();
        s.seed_vault("wiki", "Wiki", Path::new("/tmp/wiki/book"))
            .await
            .unwrap();

        let g = s.create_group("Readers").await.unwrap();
        s.add_group_member(g, "alice@x.fr").await.unwrap();
        s.set_vault_group_role("wiki", g, "read").await.unwrap();

        assert_eq!(
            s.access_for("alice@x.fr", "wiki").await.unwrap(),
            Access::Read
        );
        assert_eq!(
            s.access_for("bob@x.fr", "wiki").await.unwrap(),
            Access::None
        );

        let alice = s.accessible_vaults("alice@x.fr").await.unwrap();
        assert_eq!(alice.len(), 1);
        assert!(!alice[0].personal);
        assert_eq!(alice[0].role, "read");
    }

    #[tokio::test]
    async fn write_role_comes_from_the_strongest_group() {
        let s = st("strongest").await;
        s.ensure_admin("admin@x.fr", "pw").await.unwrap();
        s.create_user("alice@x.fr", "pw", "reader").await.unwrap();
        s.seed_vault("team", "Team", Path::new("/tmp/team/book"))
            .await
            .unwrap();
        let readers = s.create_group("Readers").await.unwrap();
        let writers = s.create_group("Writers").await.unwrap();
        s.add_group_member(readers, "alice@x.fr").await.unwrap();
        s.add_group_member(writers, "alice@x.fr").await.unwrap();
        s.set_vault_group_role("team", readers, "read")
            .await
            .unwrap();
        s.set_vault_group_role("team", writers, "write")
            .await
            .unwrap();

        assert_eq!(
            s.access_for("alice@x.fr", "team").await.unwrap(),
            Access::Write
        );
        assert_eq!(
            s.accessible_vaults("alice@x.fr").await.unwrap()[0].role,
            "write",
            "the strongest role wins in the listing too"
        );
    }

    #[tokio::test]
    async fn revoking_membership_removes_access() {
        let s = st("revoke").await;
        s.ensure_admin("admin@x.fr", "pw").await.unwrap();
        s.create_user("alice@x.fr", "pw", "reader").await.unwrap();
        s.seed_vault("wiki", "Wiki", Path::new("/tmp/wiki/book"))
            .await
            .unwrap();
        let g = s.create_group("Readers").await.unwrap();
        s.add_group_member(g, "alice@x.fr").await.unwrap();
        s.set_vault_group_role("wiki", g, "read").await.unwrap();
        assert!(s.access_for("alice@x.fr", "wiki").await.unwrap().can_read());

        s.remove_group_member(g, "alice@x.fr").await.unwrap();
        assert_eq!(
            s.access_for("alice@x.fr", "wiki").await.unwrap(),
            Access::None
        );
        assert!(s.accessible_vaults("alice@x.fr").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn admins_see_everything_including_personal_vaults() {
        let s = st("adminall").await;
        s.ensure_admin("admin@x.fr", "pw").await.unwrap();
        s.create_user("alice@x.fr", "pw", "reader").await.unwrap();
        s.create_personal_vault("alice@x.fr", "secret", "S", Path::new("/tmp/s/book"))
            .await
            .unwrap();
        s.seed_vault("shared", "Shared", Path::new("/tmp/sh/book"))
            .await
            .unwrap();

        let all = s.accessible_vaults("admin@x.fr").await.unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(
            s.access_for("admin@x.fr", "secret").await.unwrap(),
            Access::Write
        );
    }

    #[tokio::test]
    async fn unknown_user_and_unknown_vault_have_no_access() {
        let s = st("unknown").await;
        s.seed_vault("v", "V", Path::new("/tmp/v/book"))
            .await
            .unwrap();
        assert_eq!(s.access_for("ghost@x.fr", "v").await.unwrap(), Access::None);
        assert_eq!(
            s.access_for("admin@x.fr", "nope").await.unwrap(),
            Access::None
        );
        assert!(s.accessible_vaults("ghost@x.fr").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn display_name_round_trips_and_can_be_cleared() {
        let s = st("display").await;
        s.ensure_admin("admin@x.fr", "pw").await.unwrap();
        s.set_display_name("admin@x.fr", "  Ada Lovelace  ")
            .await
            .unwrap();
        let u = s.verify_login("admin@x.fr", "pw").await.unwrap().unwrap();
        assert_eq!(u.display_name.as_deref(), Some("Ada Lovelace"));
        s.set_display_name("admin@x.fr", "   ").await.unwrap();
        let u = s.verify_login("admin@x.fr", "pw").await.unwrap().unwrap();
        assert_eq!(u.display_name, None, "blank clears the name");
    }

    // ─── Phase 10 / PLAN 10-01: API tokens ────────────────────────────────

    async fn user_id(s: &Store, email: &str) -> i64 {
        let (id,): (i64,) = sqlx::query_as("SELECT id FROM users WHERE email = ?")
            .bind(email)
            .fetch_one(&s.pool)
            .await
            .unwrap();
        id
    }

    #[tokio::test]
    async fn api_token_is_returned_once_and_stored_hashed() {
        let s = st("api-token").await;
        s.create_user("tok@x.fr", "pw", "reader").await.unwrap();
        let uid = user_id(&s, "tok@x.fr").await;

        let (id, plain) = s.create_api_token(uid, "laptop").await.unwrap();
        assert!(plain.starts_with("mn_"), "plaintext carries the mn_ prefix");

        // The DB holds ONLY the sha256 hex of the plaintext — never the plaintext.
        let (stored_hash,): (String,) =
            sqlx::query_as("SELECT token_hash FROM api_tokens WHERE id = ?")
                .bind(id)
                .fetch_one(&s.pool)
                .await
                .unwrap();
        use sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        h.update(plain.as_bytes());
        assert_eq!(stored_hash, hex::encode(h.finalize()));
        assert!(!stored_hash.contains(&plain));

        // A second token for the same user is distinct.
        let (_, plain2) = s.create_api_token(uid, "phone").await.unwrap();
        assert_ne!(plain, plain2);
    }

    #[tokio::test]
    async fn api_token_resolves_user_and_records_last_used() {
        let s = st("api-token").await;
        s.create_user("tok@x.fr", "pw", "reader").await.unwrap();
        let uid = user_id(&s, "tok@x.fr").await;
        let (_, plain) = s.create_api_token(uid, "ci").await.unwrap();

        let u = s
            .user_for_api_token(&plain)
            .await
            .unwrap()
            .expect("valid token resolves");
        assert_eq!(u.email, "tok@x.fr");

        let (last_used,): (Option<i64>,) =
            sqlx::query_as("SELECT last_used_at FROM api_tokens WHERE user_id = ?")
                .bind(uid)
                .fetch_one(&s.pool)
                .await
                .unwrap();
        assert!(last_used.is_some(), "usage is recorded");
    }

    #[tokio::test]
    async fn unknown_or_revoked_api_token_is_rejected() {
        let s = st("api-token").await;
        s.create_user("tok@x.fr", "pw", "reader").await.unwrap();
        let uid = user_id(&s, "tok@x.fr").await;

        assert!(s
            .user_for_api_token("mn_never-issued")
            .await
            .unwrap()
            .is_none());

        let (id, plain) = s.create_api_token(uid, "doomed").await.unwrap();
        assert!(s.user_for_api_token(&plain).await.unwrap().is_some());
        assert!(
            s.revoke_api_token(uid, id).await.unwrap(),
            "owner can revoke"
        );
        assert!(
            s.user_for_api_token(&plain).await.unwrap().is_none(),
            "revoked token stops resolving"
        );
    }

    #[tokio::test]
    async fn revoke_is_scoped_to_the_owner() {
        let s = st("api-token").await;
        s.create_user("alice@x.fr", "pw", "reader").await.unwrap();
        s.create_user("bob@x.fr", "pw", "reader").await.unwrap();
        let alice = user_id(&s, "alice@x.fr").await;
        let bob = user_id(&s, "bob@x.fr").await;

        let (id, _) = s.create_api_token(alice, "mine").await.unwrap();
        assert!(
            !s.revoke_api_token(bob, id).await.unwrap(),
            "bob cannot revoke alice's token"
        );
        assert_eq!(s.list_api_tokens(alice).await.unwrap().len(), 1);
    }
}

#[cfg(test)]
mod share_tests {
    use super::*;

    async fn st(_name: &str) -> Store {
        Store::connect_memory().await.expect("store")
    }

    #[tokio::test]
    async fn share_vault_upserts_role_and_unhides() {
        let s = st("share-upsert").await;
        s.create_user("owner@x.fr", "pw", "reader").await.unwrap();
        s.create_user("b@x.fr", "pw", "reader").await.unwrap();
        s.create_personal_vault(
            "owner@x.fr",
            "book",
            "Book",
            Path::new("/tmp/share-up/book"),
        )
        .await
        .unwrap();

        s.share_vault("book", "b@x.fr", "reader").await.unwrap();
        let shares = s.list_shares("book").await.unwrap();
        assert_eq!(shares.len(), 1);
        assert_eq!(
            (shares[0].0.as_str(), shares[0].1.as_str()),
            ("b@x.fr", "reader")
        );
        assert!(!shares[0].2, "fresh share is not hidden");

        // Hidden, then re-shared with a new role: role updates AND hidden clears.
        assert!(s.hide_share("book", "b@x.fr").await.unwrap());
        s.share_vault("book", "b@x.fr", "writer").await.unwrap();
        let shares = s.list_shares("book").await.unwrap();
        assert_eq!(shares.len(), 1, "upsert must not duplicate the row");
        assert_eq!(shares[0].1, "writer");
        assert!(!shares[0].2, "re-sharing clears the hidden flag");

        // Guards: unknown slug and unknown role are refused.
        assert!(s.share_vault("nope", "b@x.fr", "reader").await.is_err());
        assert!(s.share_vault("book", "b@x.fr", "admin").await.is_err());
    }

    #[tokio::test]
    async fn revoke_and_hide_share_behave_differently() {
        let s = st("share-revoke-hide").await;
        s.create_user("owner@x.fr", "pw", "reader").await.unwrap();
        s.create_user("b@x.fr", "pw", "reader").await.unwrap();
        s.create_personal_vault(
            "owner@x.fr",
            "book",
            "Book",
            Path::new("/tmp/share-rh/book"),
        )
        .await
        .unwrap();
        s.share_vault("book", "b@x.fr", "reader").await.unwrap();

        // hide: the row survives with hidden=1 (owner's list still shows it).
        assert!(s.hide_share("book", "b@x.fr").await.unwrap());
        let shares = s.list_shares("book").await.unwrap();
        assert_eq!(shares.len(), 1, "hidden share stays in the owner's list");
        assert!(shares[0].2, "hidden flag set");

        // revoke: the row is gone.
        assert!(s.revoke_share("book", "b@x.fr").await.unwrap());
        assert!(s.list_shares("book").await.unwrap().is_empty());
        assert!(
            !s.revoke_share("book", "b@x.fr").await.unwrap(),
            "second revoke is a no-op"
        );
        assert!(
            !s.hide_share("book", "b@x.fr").await.unwrap(),
            "hide on missing row is false"
        );
    }

    #[tokio::test]
    async fn share_reshare_matrix() {
        let s = st("reshare-matrix").await;
        s.ensure_admin("admin@x.fr", "pw").await.unwrap();
        s.create_user("owner@x.fr", "pw", "reader").await.unwrap();
        s.create_user("reader@x.fr", "pw", "reader").await.unwrap();
        s.create_user("writer@x.fr", "pw", "reader").await.unwrap();
        s.create_personal_vault(
            "owner@x.fr",
            "book",
            "Book",
            Path::new("/tmp/share-mx/book"),
        )
        .await
        .unwrap();
        s.share_vault("book", "reader@x.fr", "reader")
            .await
            .unwrap();
        s.share_vault("book", "writer@x.fr", "writer")
            .await
            .unwrap();

        // Owner and admin can always share.
        assert!(s.can_share("owner@x.fr", "book").await.unwrap());
        assert!(s.can_share("admin@x.fr", "book").await.unwrap());
        // Sharees cannot re-share while the vault toggle is off.
        assert!(!s.can_share("reader@x.fr", "book").await.unwrap());
        assert!(!s.can_share("writer@x.fr", "book").await.unwrap());

        // Toggle on: both sharees may re-share.
        s.set_allow_reshare("book", true).await.unwrap();
        assert!(s.can_share("reader@x.fr", "book").await.unwrap());
        assert!(s.can_share("writer@x.fr", "book").await.unwrap());

        // A hidden share does not grant re-share rights.
        s.hide_share("book", "writer@x.fr").await.unwrap();
        assert!(!s.can_share("writer@x.fr", "book").await.unwrap());
        s.hide_share("book", "writer@x.fr").await.unwrap(); // no-op, still hidden
        s.share_vault("book", "writer@x.fr", "writer")
            .await
            .unwrap(); // un-hide

        // Unknown email and revoked sharee: never.
        assert!(!s.can_share("ghost@x.fr", "book").await.unwrap());
        s.revoke_share("book", "reader@x.fr").await.unwrap();
        assert!(!s.can_share("reader@x.fr", "book").await.unwrap());

        // Toggle off again: sharees lose re-share rights.
        s.set_allow_reshare("book", false).await.unwrap();
        assert!(!s.can_share("writer@x.fr", "book").await.unwrap());
        assert!(s.can_share("owner@x.fr", "book").await.unwrap());
    }

    #[tokio::test]
    async fn rename_vault_keeps_slug() {
        let s = st("rename").await;
        s.seed_vault("book", "Old name", Path::new("/tmp/rename/book"))
            .await
            .unwrap();
        s.rename_vault("book", "New name").await.unwrap();
        assert_eq!(
            s.vault_name("book").await.unwrap().as_deref(),
            Some("New name")
        );
        let slugs: Vec<String> = s
            .list_all_vaults()
            .await
            .unwrap()
            .into_iter()
            .map(|v| v.slug)
            .collect();
        assert_eq!(
            slugs,
            vec!["book".to_string()],
            "slug is deliberately unchanged"
        );
    }

    #[tokio::test]
    async fn user_exists_reports_registered_accounts() {
        let s = st("user-exists").await;
        s.create_user("real@x.fr", "pw", "reader").await.unwrap();
        assert!(s.user_exists("real@x.fr").await.unwrap());
        assert!(!s.user_exists("ghost@x.fr").await.unwrap());
    }

    #[tokio::test]
    async fn grant_vault_to_all_groups_grants_read_to_every_group_and_is_idempotent() {
        let s = st("grant-all").await;
        s.seed_vault("docs", "Docs", Path::new("/tmp/grant-all/book"))
            .await
            .unwrap();
        let g1 = s.create_group("free").await.unwrap();
        let g2 = s.create_group("team").await.unwrap();
        let g3 = s.create_group("power").await.unwrap();
        s.set_vault_group_role("docs", g3, "write").await.unwrap();

        s.grant_vault_to_all_groups("docs").await.unwrap();
        let mut roles = s.vault_group_roles("docs").await.unwrap();
        roles.sort();
        assert_eq!(roles.len(), 3);
        assert!(roles.iter().any(|(id, _, r)| *id == g1 && r == "read"));
        assert!(roles.iter().any(|(id, _, r)| *id == g2 && r == "read"));
        assert!(
            roles.iter().any(|(id, _, r)| *id == g3 && r == "write"),
            "an existing stronger role is never downgraded"
        );

        // Idempotent: running the sweep again changes nothing.
        s.grant_vault_to_all_groups("docs").await.unwrap();
        assert_eq!(s.vault_group_roles("docs").await.unwrap().len(), 3);
    }

    // ---------- Task 3: ACL union — shares feed access_for/accessible_vaults ----------

    #[tokio::test]
    async fn share_grants_read_and_writer_grants_write() {
        let s = st("share-acl").await;
        s.ensure_admin("admin@x.fr", "pw").await.unwrap();
        s.create_user("owner@x.fr", "pw", "reader").await.unwrap();
        s.create_user("r@x.fr", "pw", "reader").await.unwrap();
        s.create_user("w@x.fr", "pw", "reader").await.unwrap();
        s.create_personal_vault("owner@x.fr", "book", "Book", Path::new("/tmp/acl-rw/book"))
            .await
            .unwrap();
        s.share_vault("book", "r@x.fr", "reader").await.unwrap();
        s.share_vault("book", "w@x.fr", "writer").await.unwrap();

        assert_eq!(s.access_for("r@x.fr", "book").await.unwrap(), Access::Read);
        assert_eq!(s.access_for("w@x.fr", "book").await.unwrap(), Access::Write);

        let r = s.accessible_vaults("r@x.fr").await.unwrap();
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].vault.slug, "book");
        assert_eq!(r[0].role, "read");
        assert!(!r[0].personal);
        assert!(r[0].direct_share, "share-derived rows carry direct_share");

        let w = s.accessible_vaults("w@x.fr").await.unwrap();
        assert_eq!(w.len(), 1);
        assert_eq!(w[0].role, "write");
        assert!(w[0].direct_share);

        // Non-share rows never carry the flag.
        let owner = s.accessible_vaults("owner@x.fr").await.unwrap();
        assert_eq!(owner.len(), 1);
        assert!(!owner[0].direct_share, "own personal vault is not a share");
        let admin = s.accessible_vaults("admin@x.fr").await.unwrap();
        assert!(
            admin.iter().all(|av| !av.direct_share),
            "admin rows are not shares"
        );
    }

    #[tokio::test]
    async fn hidden_share_invisible_but_row_survives() {
        let s = st("share-hidden").await;
        s.create_user("owner@x.fr", "pw", "reader").await.unwrap();
        s.create_user("r@x.fr", "pw", "reader").await.unwrap();
        s.create_personal_vault("owner@x.fr", "book", "Book", Path::new("/tmp/acl-hid/book"))
            .await
            .unwrap();
        s.share_vault("book", "r@x.fr", "reader").await.unwrap();
        assert_eq!(s.access_for("r@x.fr", "book").await.unwrap(), Access::Read);

        assert!(s.hide_share("book", "r@x.fr").await.unwrap());
        assert!(s.accessible_vaults("r@x.fr").await.unwrap().is_empty());
        assert_eq!(s.access_for("r@x.fr", "book").await.unwrap(), Access::None);

        // The owner's share list is unchanged — the row survives with hidden=1.
        let shares = s.list_shares("book").await.unwrap();
        assert_eq!(shares.len(), 1);
        assert!(shares[0].2);
    }

    #[tokio::test]
    async fn share_writer_yields_access_write_for_webdav_and_refresh() {
        let s = st("share-write").await;
        s.create_user("owner@x.fr", "pw", "reader").await.unwrap();
        s.create_user("w@x.fr", "pw", "reader").await.unwrap();
        s.create_user("r@x.fr", "pw", "reader").await.unwrap();
        s.create_personal_vault("owner@x.fr", "book", "Book", Path::new("/tmp/acl-wd/book"))
            .await
            .unwrap();
        s.share_vault("book", "w@x.fr", "writer").await.unwrap();
        s.share_vault("book", "r@x.fr", "reader").await.unwrap();

        // WebDAV PUT and Refresh gate on can_write() — a writer share passes.
        assert!(s.access_for("w@x.fr", "book").await.unwrap().can_write());
        assert!(s.access_for("w@x.fr", "book").await.unwrap().can_read());
        // A reader share reads but never writes.
        assert!(s.access_for("r@x.fr", "book").await.unwrap().can_read());
        assert!(!s.access_for("r@x.fr", "book").await.unwrap().can_write());
    }

    #[tokio::test]
    async fn accessible_vaults_union_dedupes_group_and_share() {
        let s = st("share-union").await;
        s.create_user("alice@x.fr", "pw", "reader").await.unwrap();
        s.seed_vault("wiki", "Wiki", Path::new("/tmp/acl-union/book"))
            .await
            .unwrap();
        let g = s.create_group("Readers").await.unwrap();
        s.add_group_member(g, "alice@x.fr").await.unwrap();
        s.set_vault_group_role("wiki", g, "read").await.unwrap();
        // Same vault ALSO shared directly with the stronger writer role.
        s.share_vault("wiki", "alice@x.fr", "writer").await.unwrap();

        let alice = s.accessible_vaults("alice@x.fr").await.unwrap();
        assert_eq!(alice.len(), 1, "granted both ways: appears exactly once");
        assert_eq!(alice[0].role, "write", "strongest role wins");
        assert_eq!(
            s.access_for("alice@x.fr", "wiki").await.unwrap(),
            Access::Write
        );
    }

    #[tokio::test]
    async fn share_resolves_when_user_registers_later() {
        let s = st("share-pending").await;
        s.create_user("owner@x.fr", "pw", "reader").await.unwrap();
        s.create_personal_vault(
            "owner@x.fr",
            "book",
            "Book",
            Path::new("/tmp/acl-late/book"),
        )
        .await
        .unwrap();
        // Pending share: the email is not registered yet.
        s.share_vault("book", "late@x.fr", "reader").await.unwrap();
        assert!(s.accessible_vaults("late@x.fr").await.unwrap().is_empty());
        assert_eq!(
            s.access_for("late@x.fr", "book").await.unwrap(),
            Access::None
        );

        // Once the user exists, the share resolves with no further action.
        s.create_user("late@x.fr", "pw", "reader").await.unwrap();
        assert_eq!(
            s.access_for("late@x.fr", "book").await.unwrap(),
            Access::Read
        );
        let late = s.accessible_vaults("late@x.fr").await.unwrap();
        assert_eq!(late.len(), 1);
        assert_eq!(late[0].vault.slug, "book");
    }
}

// ---------- Task 4: access_log insert, aggregation, 90-day prune ----------

#[cfg(test)]
mod access_log_tests {
    use super::*;

    async fn st(_name: &str) -> Store {
        Store::connect_memory().await.expect("store")
    }

    #[tokio::test]
    async fn access_log_roundtrip_and_aggregation() {
        let s = st("access-log").await;

        // Fresh rows via log_access (today, datetime('now') default).
        s.log_access("a@x.fr", "wiki", "web", "/index.html")
            .await
            .unwrap();
        s.log_access("a@x.fr", "wiki", "web", "/index.html")
            .await
            .unwrap();
        s.log_access("a@x.fr", "wiki", "web", "/setup.html")
            .await
            .unwrap();
        s.log_access("b@x.fr", "wiki", "mcp", "/index.html")
            .await
            .unwrap();

        // Yesterday's rows inserted directly with an explicit ts.
        for (email, source, path) in [
            ("a@x.fr", "web", "/index.html"),
            ("a@x.fr", "web", "/old.html"),
            ("b@x.fr", "mcp", "/index.html"),
        ] {
            sqlx::query(
                "INSERT INTO access_log (vault_slug, email, source, path, ts)  VALUES ('wiki', ?, ?, ?, datetime('now', '-1 day'))",
            )
            .bind(email)
            .bind(source)
            .bind(path)
            .execute(&s.pool)
            .await
            .unwrap();
        }

        // Per-day grouping: two days, each split by source, newest first.
        // Phase 19 (D-06 groundwork): days=90 = today's retention ceiling,
        // so the window keeps the pre-0014 behavior.
        let per_day = s.stats_per_day("wiki", 90).await.unwrap();
        assert_eq!(per_day.len(), 4, "2 days x sources present, grouped");
        let today: (String,) = sqlx::query_as("SELECT date('now')")
            .fetch_one(&s.pool)
            .await
            .unwrap();
        let today = today.0;
        assert_eq!(per_day[0].0, today, "newest day first");
        let mut today_rows: Vec<(String, i64)> = per_day
            .iter()
            .filter(|r| r.0 == today)
            .map(|r| (r.1.clone(), r.2))
            .collect();
        today_rows.sort();
        assert_eq!(
            today_rows,
            vec![("mcp".to_string(), 1), ("web".to_string(), 3)]
        );
        let yesterday_rows: Vec<(String, i64)> = per_day
            .iter()
            .filter(|r| r.0 != today)
            .map(|r| (r.1.clone(), r.2))
            .collect();
        assert_eq!(yesterday_rows.len(), 2, "yesterday: web + mcp groups");

        // Top pages: web-only, most-hit first. /index.html has 3 web hits,
        // /setup.html 1, /old.html 1 — the mcp /index.html hit must not count.
        let top = s.stats_top_pages("wiki", 90).await.unwrap();
        assert_eq!(top[0], ("/index.html".to_string(), 3));
        assert!(top.iter().all(|(p, _)| p != "/never.html"));
        assert_eq!(top.iter().map(|(_, c)| c).sum::<i64>(), 5);

        // Own count: all sources for (slug, email).
        assert_eq!(s.stats_own_count("wiki", "a@x.fr", 90).await.unwrap(), 5);
        assert_eq!(s.stats_own_count("wiki", "b@x.fr", 90).await.unwrap(), 2);
        assert_eq!(s.stats_own_count("wiki", "z@x.fr", 90).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn prune_access_log_removes_only_old_rows() {
        let s = st("access-prune").await;
        s.log_access("a@x.fr", "wiki", "web", "/fresh.html")
            .await
            .unwrap();

        // One row 91 days old — beyond the 90-day retention window.
        sqlx::query(
            "INSERT INTO access_log (vault_slug, email, source, path, ts)  VALUES ('wiki', 'a@x.fr', 'web', '/old.html', datetime('now', '-91 days'))",
        )
        .execute(&s.pool)
        .await
        .unwrap();

        let removed = s.prune_access_log().await.unwrap();
        assert_eq!(removed, 1);

        let remaining: Vec<(String,)> = sqlx::query_as("SELECT path FROM access_log ORDER BY path")
            .fetch_all(&s.pool)
            .await
            .unwrap();
        assert_eq!(remaining, vec![("/fresh.html".to_string(),)]);

        // Idempotent: a second prune deletes nothing.
        assert_eq!(s.prune_access_log().await.unwrap(), 0);
    }

    // ---------- Phase 19 / PLAN 19-01 Task 1: migration 0014 (D-01, D-04, D-07) ----------

    #[tokio::test]
    async fn access_log_accepts_all_three_sources() {
        // Phase 19 (D-07): after the 0014 rebuild the CHECK accepts all of
        // web, mcp and api — one insert per source, three rows counted.
        let s = st("sources").await;
        for source in ["web", "mcp", "api"] {
            sqlx::query(
                "INSERT INTO access_log (vault_slug, email, source, path) \
                 VALUES ('wiki', 'a@x.fr', ?, '/x')",
            )
            .bind(source)
            .execute(&s.pool)
            .await
            .unwrap();
        }
        let (n,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM access_log")
            .fetch_one(&s.pool)
            .await
            .unwrap();
        assert_eq!(n, 3, "web + mcp + api all accepted");
    }

    #[tokio::test]
    async fn access_log_indexes_survive_rebuild() {
        // Phase 19 (T-19-02): the table rebuild must recreate BOTH original
        // indexes — a forgotten index would silently skew every stats query.
        let s = st("idx-rebuild").await;
        let (n,): (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM sqlite_master \
             WHERE type='index' AND name IN ('idx_access_log_slug_ts','idx_access_log_email')",
        )
        .fetch_one(&s.pool)
        .await
        .unwrap();
        assert_eq!(n, 2, "both access_log indexes recreated after rename");
    }

    #[tokio::test]
    async fn mcp_activity_rejects_bad_tool_and_status() {
        // Phase 19 (D-01/D-02): the tool CHECK pins the 3 vault-scoped tools
        // and the status CHECK pins ok|error.
        let s = st("mcp-act").await;
        let bad_tool = sqlx::query(
            "INSERT INTO mcp_activity (vault_slug, email, tool, status) \
             VALUES ('wiki', 'a@x.fr', 'evil', 'ok')",
        )
        .execute(&s.pool)
        .await;
        assert!(bad_tool.is_err(), "tool CHECK must reject 'evil'");
        let bad_status = sqlx::query(
            "INSERT INTO mcp_activity (vault_slug, email, tool, status) \
             VALUES ('wiki', 'a@x.fr', 'read_note', 'boom')",
        )
        .execute(&s.pool)
        .await;
        assert!(bad_status.is_err(), "status CHECK must reject 'boom'");
        sqlx::query(
            "INSERT INTO mcp_activity (vault_slug, email, tool, args, status, \
             latency_ms, resp_size, excerpt) \
             VALUES ('wiki', 'a@x.fr', 'read_note', 'note.md', 'ok', 12, 340, 'first line')",
        )
        .execute(&s.pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn search_queries_rejects_bad_source() {
        // Phase 19 (D-04): search queries come from mcp or api only — 'web'
        // search is client-side mdBook and is out of scope.
        let s = st("search-q").await;
        let bad = sqlx::query(
            "INSERT INTO search_queries (vault_slug, email, query, source) \
             VALUES ('wiki', 'a@x.fr', 'hello', 'web')",
        )
        .execute(&s.pool)
        .await;
        assert!(bad.is_err(), "source CHECK must reject 'web'");
        for source in ["mcp", "api"] {
            sqlx::query(
                "INSERT INTO search_queries (vault_slug, email, query, source) \
                 VALUES ('wiki', 'a@x.fr', 'hello', ?)",
            )
            .bind(source)
            .execute(&s.pool)
            .await
            .unwrap();
        }
    }

    // ---------- Phase 19 / PLAN 19-01 Task 2: accessors, date range, prunes ----------

    #[tokio::test]
    async fn mcp_activity_roundtrip_newest_first() {
        let s = st("mcp-round").await;
        s.log_mcp_activity("a@x.fr", "wiki", "list_notes", "", "ok", 5, 100, "a.md")
            .await
            .unwrap();
        // Backdate the first row so newest-first ordering is time-driven.
        sqlx::query(
            "UPDATE mcp_activity SET ts = datetime('now', '-1 day') WHERE tool = 'list_notes'",
        )
        .execute(&s.pool)
        .await
        .unwrap();
        s.log_mcp_activity(
            "b@x.fr",
            "wiki",
            "read_note",
            "note.md",
            "error",
            42,
            0,
            "boom",
        )
        .await
        .unwrap();

        let rows = s.recent_mcp_activity("wiki", 90, 10).await.unwrap();
        assert_eq!(rows.len(), 2);
        // Newest first: read_note, all 8 fields (ts, tool, email, args,
        // status, latency_ms, resp_size, excerpt).
        let (ts, tool, email, args, status, latency, size, excerpt) = &rows[0];
        assert!(!ts.is_empty());
        assert_eq!(
            (
                tool.as_str(),
                email.as_str(),
                args.as_str(),
                status.as_str()
            ),
            ("read_note", "b@x.fr", "note.md", "error")
        );
        assert_eq!((*latency, *size, excerpt.as_str()), (42, 0, "boom"));
        let (ts2, tool2, email2, args2, status2, latency2, size2, excerpt2) = &rows[1];
        assert!(!ts2.is_empty());
        assert_eq!(
            (
                tool2.as_str(),
                email2.as_str(),
                args2.as_str(),
                status2.as_str()
            ),
            ("list_notes", "a@x.fr", "", "ok")
        );
        assert_eq!((*latency2, *size2, excerpt2.as_str()), (5, 100, "a.md"));
    }

    #[tokio::test]
    async fn recent_mcp_activity_respects_days() {
        let s = st("mcp-days").await;
        s.log_mcp_activity("a@x.fr", "wiki", "read_note", "old.md", "ok", 1, 1, "old")
            .await
            .unwrap();
        sqlx::query("UPDATE mcp_activity SET ts = datetime('now', '-100 days')")
            .execute(&s.pool)
            .await
            .unwrap();
        s.log_mcp_activity(
            "a@x.fr",
            "wiki",
            "read_note",
            "fresh.md",
            "ok",
            2,
            2,
            "fresh",
        )
        .await
        .unwrap();

        let rows = s.recent_mcp_activity("wiki", 90, 10).await.unwrap();
        assert_eq!(rows.len(), 1, "the 100-day-old row is outside days=90");
        assert_eq!(rows[0].3, "fresh.md", "only the fresh row survives");
    }

    #[tokio::test]
    async fn top_search_queries_aggregates_and_orders() {
        let s = st("search-top").await;
        s.log_search_query("a@x.fr", "wiki", "rust", "mcp")
            .await
            .unwrap();
        s.log_search_query("a@x.fr", "wiki", "rust", "api")
            .await
            .unwrap();
        s.log_search_query("b@x.fr", "wiki", "axum", "mcp")
            .await
            .unwrap();
        s.log_search_query("b@x.fr", "wiki", "beta", "api")
            .await
            .unwrap();

        let top = s.top_search_queries("wiki", 90, 10).await.unwrap();
        assert_eq!(top[0], ("rust".to_string(), 2), "most-counted first");
        // 1-vs-1 tie broken by query ASC.
        assert_eq!(top[1], ("axum".to_string(), 1));
        assert_eq!(top[2], ("beta".to_string(), 1));
    }

    #[tokio::test]
    async fn recent_search_queries_newest_first() {
        let s = st("search-recent").await;
        s.log_search_query("a@x.fr", "wiki", "older", "mcp")
            .await
            .unwrap();
        sqlx::query(
            "UPDATE search_queries SET ts = datetime('now', '-1 day') WHERE query = 'older'",
        )
        .execute(&s.pool)
        .await
        .unwrap();
        s.log_search_query("a@x.fr", "wiki", "newer", "api")
            .await
            .unwrap();

        let recent = s.recent_search_queries("wiki", 90, 10).await.unwrap();
        assert_eq!(
            recent,
            vec!["newer".to_string(), "older".to_string()],
            "raw query strings, newest first"
        );
    }

    #[tokio::test]
    async fn log_search_query_trims_and_caps() {
        // R-19-03: raw query text is capped at the store chokepoint — trimmed,
        // capped at 200 chars (same discipline as args/excerpt), and a query
        // blank after trimming stores no row.
        let s = st("search-cap").await;
        let long: String = "ü".repeat(300); // multibyte: cap must be char-based
        s.log_search_query("a@x.fr", "wiki", &long, "mcp")
            .await
            .unwrap();
        s.log_search_query("a@x.fr", "wiki", "  padded  ", "api")
            .await
            .unwrap();
        s.log_search_query("a@x.fr", "wiki", "   ", "mcp")
            .await
            .unwrap();

        let rows: Vec<(String,)> =
            sqlx::query_as("SELECT query FROM search_queries WHERE vault_slug = 'wiki'")
                .fetch_all(&s.pool)
                .await
                .unwrap();
        let stored: Vec<String> = rows.into_iter().map(|r| r.0).collect();
        assert_eq!(
            stored.len(),
            2,
            "blank query must not be stored: {stored:?}"
        );
        assert!(stored.contains(&"padded".to_string()), "{stored:?}");
        let capped = stored
            .iter()
            .find(|q| q.starts_with("ü"))
            .expect("capped long query present");
        assert_eq!(
            capped.chars().count(),
            200,
            "cap must be 200 chars, UTF-8-safe"
        );
    }

    #[tokio::test]
    async fn prune_mcp_activity_removes_only_old_rows() {
        let s = st("mcp-prune").await;
        s.log_mcp_activity("a@x.fr", "wiki", "read_note", "fresh.md", "ok", 1, 1, "f")
            .await
            .unwrap();
        // One row 91 days old — beyond the 90-day retention window.
        sqlx::query(
            "INSERT INTO mcp_activity (vault_slug, email, tool, status, ts) \
             VALUES ('wiki', 'a@x.fr', 'read_note', 'ok', datetime('now', '-91 days'))",
        )
        .execute(&s.pool)
        .await
        .unwrap();

        let removed = s.prune_mcp_activity().await.unwrap();
        assert_eq!(removed, 1);
        let remaining: Vec<(String,)> = sqlx::query_as("SELECT args FROM mcp_activity")
            .fetch_all(&s.pool)
            .await
            .unwrap();
        assert_eq!(remaining, vec![("fresh.md".to_string(),)]);
        // Idempotent: a second prune deletes nothing.
        assert_eq!(s.prune_mcp_activity().await.unwrap(), 0);
    }

    #[tokio::test]
    async fn prune_search_queries_removes_only_old_rows() {
        let s = st("search-prune").await;
        s.log_search_query("a@x.fr", "wiki", "fresh", "mcp")
            .await
            .unwrap();
        // One row 91 days old — beyond the 90-day retention window.
        sqlx::query(
            "INSERT INTO search_queries (vault_slug, email, query, source, ts) \
             VALUES ('wiki', 'a@x.fr', 'old', 'api', datetime('now', '-91 days'))",
        )
        .execute(&s.pool)
        .await
        .unwrap();

        let removed = s.prune_search_queries().await.unwrap();
        assert_eq!(removed, 1);
        let remaining: Vec<(String,)> = sqlx::query_as("SELECT query FROM search_queries")
            .fetch_all(&s.pool)
            .await
            .unwrap();
        assert_eq!(remaining, vec![("fresh".to_string(),)]);
        // Idempotent: a second prune deletes nothing.
        assert_eq!(s.prune_search_queries().await.unwrap(), 0);
    }

    #[tokio::test]
    async fn stats_top_pages_respects_days() {
        // Phase 19 (D-06 groundwork): the days window excludes older rows.
        let s = st("top-days").await;
        s.log_access("a@x.fr", "wiki", "web", "/fresh.html")
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO access_log (vault_slug, email, source, path, ts) \
             VALUES ('wiki', 'a@x.fr', 'web', '/old.html', datetime('now', '-10 days'))",
        )
        .execute(&s.pool)
        .await
        .unwrap();

        let week = s.stats_top_pages("wiki", 7).await.unwrap();
        assert!(week.iter().any(|(p, _)| p == "/fresh.html"));
        assert!(!week.iter().any(|(p, _)| p == "/old.html"), "10 days > 7");

        let quarter = s.stats_top_pages("wiki", 90).await.unwrap();
        assert!(
            quarter.iter().any(|(p, _)| p == "/old.html"),
            "10 days < 90"
        );
    }
}

// ---------- Phase 13 / PLAN 13-01 Task 1: vault_changes (REQ-CHG-001) ----------

#[cfg(test)]
mod vault_changes_tests {
    use super::*;

    async fn st() -> Store {
        Store::connect_memory().await.expect("store")
    }

    #[tokio::test]
    async fn vault_changes_migration_shape() {
        let s = st().await;
        s.seed_vault("vcshape", "VCShape", Path::new("/tmp/vcshape/book"))
            .await
            .unwrap();
        // Raw INSERT with explicit columns; ts falls back to datetime('now').
        sqlx::query(
            "INSERT INTO vault_changes (vault_slug, event_id, kind, path) \
             VALUES ('vcshape', 'e-1', 'added', 'src/new.md')",
        )
        .execute(&s.pool)
        .await
        .unwrap();
        let (kind, path, ts): (String, String, String) =
            sqlx::query_as("SELECT kind, path, ts FROM vault_changes WHERE vault_slug = 'vcshape'")
                .fetch_one(&s.pool)
                .await
                .unwrap();
        assert_eq!(kind, "added");
        assert_eq!(path, "src/new.md");
        assert!(!ts.is_empty(), "ts defaults via datetime('now')");
    }

    #[tokio::test]
    async fn vault_changes_rejects_bad_kind() {
        let s = st().await;
        let bad = sqlx::query(
            "INSERT INTO vault_changes (vault_slug, event_id, kind, path) \
             VALUES ('v', 'e', 'renamed', '/x')",
        )
        .execute(&s.pool)
        .await;
        assert!(bad.is_err(), "kind CHECK must reject 'renamed' (D-08)");
        // The three D-08 tokens are all accepted.
        for kind in ["added", "modified", "removed"] {
            sqlx::query(
                "INSERT INTO vault_changes (vault_slug, event_id, kind, path) \
                 VALUES ('v', 'e', ?, '/x')",
            )
            .bind(kind)
            .execute(&s.pool)
            .await
            .unwrap();
        }
    }

    #[tokio::test]
    async fn vault_changes_roundtrip_and_grouping() {
        let s = st().await;
        // Event A: 2 rows (older). Event B: 1 row (newer). Explicit distinct
        // ts values so ordering is deterministic.
        for (event_id, ts, kind, path) in [
            ("e-a", "2026-01-01 10:00:00", "added", "src/a1.md"),
            ("e-a", "2026-01-01 10:00:00", "modified", "src/a2.md"),
            ("e-b", "2026-01-02 10:00:00", "removed", "src/b1.md"),
        ] {
            sqlx::query(
                "INSERT INTO vault_changes (vault_slug, event_id, kind, path, ts) \
                 VALUES ('vcwiki', ?, ?, ?, ?)",
            )
            .bind(event_id)
            .bind(kind)
            .bind(path)
            .bind(ts)
            .execute(&s.pool)
            .await
            .unwrap();
        }
        // A second vault's rows must never leak into this slug's result.
        sqlx::query(
            "INSERT INTO vault_changes (vault_slug, event_id, kind, path, ts) \
             VALUES ('other', 'e-z', 'added', 'x.md', '2026-01-03 10:00:00')",
        )
        .execute(&s.pool)
        .await
        .unwrap();

        // Phase 19 (D-06): the fixture uses fixed Jan-2026 timestamps, so
        // this test passes a 100-year window — it pins grouping/capping, the
        // window itself is pinned by the Phase 19 days tests.
        let rows = s
            .recent_vault_changes("vcwiki", 5, 30, 36500)
            .await
            .unwrap();
        assert_eq!(rows.len(), 3, "other vault's row excluded");
        assert_eq!(rows[0].0, "e-b", "newest event first");
        assert_eq!(rows[0].2, "removed");
        assert_eq!(rows[0].3, "src/b1.md");
        // Event A's rows are adjacent and share one event_id.
        assert_eq!(rows[1].0, "e-a");
        assert_eq!(rows[2].0, "e-a");
        assert_eq!(rows[1].2, "modified");
        assert_eq!(rows[2].2, "added");
        assert!(!rows[0].1.is_empty(), "ts column returned");

        // max_rows caps the flat row count.
        let capped = s.recent_vault_changes("vcwiki", 5, 2, 36500).await.unwrap();
        assert_eq!(capped.len(), 2);
    }

    #[tokio::test]
    async fn prune_vault_changes_removes_only_old_rows() {
        let s = st().await;
        s.log_vault_change("vcwiki", "e-fresh", "added", "src/fresh.md", "", false)
            .await
            .unwrap();

        // One row 91 days old — beyond the 90-day retention window (D-05).
        sqlx::query(
            "INSERT INTO vault_changes (vault_slug, event_id, kind, path, ts) \
             VALUES ('vcwiki', 'e-old', 'added', 'src/old.md', datetime('now', '-91 days'))",
        )
        .execute(&s.pool)
        .await
        .unwrap();

        assert_eq!(s.prune_vault_changes().await.unwrap(), 1);

        let remaining: Vec<(String,)> =
            sqlx::query_as("SELECT path FROM vault_changes ORDER BY path")
                .fetch_all(&s.pool)
                .await
                .unwrap();
        assert_eq!(remaining, vec![("src/fresh.md".to_string(),)]);

        // Idempotent: a second prune deletes nothing.
        assert_eq!(s.prune_vault_changes().await.unwrap(), 0);
    }

    #[tokio::test]
    async fn vault_changes_forced_actor_defaults() {
        let s = st().await;
        // A row written with only the 4 pre-0011 columns (simulating any
        // pre-existing row) must read back with the additive defaults.
        sqlx::query(
            "INSERT INTO vault_changes (vault_slug, event_id, kind, path) \
             VALUES ('vcdef', 'e-1', 'modified', 'a.md')",
        )
        .execute(&s.pool)
        .await
        .unwrap();
        let (forced, actor): (i64, String) =
            sqlx::query_as("SELECT forced, actor FROM vault_changes WHERE vault_slug = 'vcdef'")
                .fetch_one(&s.pool)
                .await
                .unwrap();
        assert_eq!(forced, 0, "forced defaults to 0 (D-05)");
        assert_eq!(actor, "", "actor defaults to '' (D-05)");
    }

    #[tokio::test]
    async fn vault_changes_forced_actor_roundtrip() {
        let s = st().await;
        s.log_vault_change("vcrt", "e-1", "modified", "a.md", "user@example.com", true)
            .await
            .unwrap();
        let (actor, forced): (String, i64) =
            sqlx::query_as("SELECT actor, forced FROM vault_changes WHERE vault_slug = 'vcrt'")
                .fetch_one(&s.pool)
                .await
                .unwrap();
        assert_eq!(actor, "user@example.com", "actor stored verbatim (D-06)");
        assert_eq!(forced, 1, "forced stored as 1 (D-05)");
    }

    #[tokio::test]
    async fn vault_changes_for_path_newest_first() {
        let s = st().await;
        // Two events touch a.md (distinct ts for deterministic ordering);
        // one event touches another path and must never leak in (D-07).
        for (event_id, ts, path) in [
            ("e-old", "2026-01-01 10:00:00", "a.md"),
            ("e-new", "2026-01-02 10:00:00", "a.md"),
            ("e-other", "2026-01-03 10:00:00", "b.md"),
        ] {
            sqlx::query(
                "INSERT INTO vault_changes \
                 (vault_slug, event_id, kind, path, actor, forced, ts) \
                 VALUES ('vcfp', ?, 'modified', ?, 'who@example.com', 1, ?)",
            )
            .bind(event_id)
            .bind(path)
            .bind(ts)
            .execute(&s.pool)
            .await
            .unwrap();
        }
        let rows = s.vault_changes_for_path("vcfp", "a.md", 10).await.unwrap();
        assert_eq!(rows.len(), 2, "only the matching path is returned");
        assert_eq!(rows[0].3, "e-new", "newest first");
        assert_eq!(rows[0].0, "2026-01-02 10:00:00", "ts first in tuple");
        assert_eq!(rows[0].1, "modified");
        assert_eq!(rows[0].2, "who@example.com", "actor feeds who/when (D-07)");
        assert_eq!(rows[0].4, 1, "forced flag returned as i64");
        assert_eq!(rows[1].3, "e-old");
        // limit is honored.
        let capped = s.vault_changes_for_path("vcfp", "a.md", 1).await.unwrap();
        assert_eq!(capped.len(), 1);
        assert_eq!(capped[0].3, "e-new", "limit keeps the newest row");
    }
}

// ---------- Phase 17 / PLAN 17-01 Task 3: user_identities + auth_events (D-11) ----------

#[cfg(test)]
mod identity_tests {
    use super::*;
    use sqlx::Row;

    async fn st() -> Store {
        Store::connect_memory().await.expect("store")
    }

    /// Migration 0012 shape: both tables exist with the exact column set,
    /// `UNIQUE(provider, iss, sub)` is enforced by a unique index, and
    /// auth_events carries NO token/code column at all (T-17-04).
    #[tokio::test]
    async fn user_identities_migration_shape() {
        let s = st().await;

        let cols: Vec<String> = sqlx::query("PRAGMA table_info(user_identities)")
            .fetch_all(&s.pool)
            .await
            .unwrap()
            .iter()
            .map(|r| r.get::<String, _>("name"))
            .collect();
        assert_eq!(
            cols,
            vec![
                "id".to_string(),
                "provider".to_string(),
                "iss".to_string(),
                "sub".to_string(),
                "user_id".to_string(),
                "linked_at".to_string(),
            ],
            "user_identities column set is locked (D-11)"
        );

        let acols: Vec<String> = sqlx::query("PRAGMA table_info(auth_events)")
            .fetch_all(&s.pool)
            .await
            .unwrap()
            .iter()
            .map(|r| r.get::<String, _>("name"))
            .collect();
        assert_eq!(
            acols,
            vec![
                "id".to_string(),
                "ts".to_string(),
                "kind".to_string(),
                "actor_email".to_string(),
                "iss".to_string(),
                "sub".to_string(),
                "detail".to_string(),
            ],
            "auth_events has no token/code column — never a credential cache (T-17-04)"
        );

        // A unique index covers exactly (provider, iss, sub) (T-17-02).
        let mut found = false;
        for idx in sqlx::query("PRAGMA index_list(user_identities)")
            .fetch_all(&s.pool)
            .await
            .unwrap()
        {
            let name: String = idx.get("name");
            let unique: i64 = idx.get("unique");
            if unique != 1 {
                continue;
            }
            let cols: Vec<String> = sqlx::query(&format!("PRAGMA index_info('{name}')"))
                .fetch_all(&s.pool)
                .await
                .unwrap()
                .iter()
                .map(|r| r.get::<String, _>("name"))
                .collect();
            if cols == vec!["provider".to_string(), "iss".to_string(), "sub".to_string()] {
                found = true;
            }
        }
        assert!(
            found,
            "UNIQUE(provider, iss, sub) must exist (D-11, T-17-02)"
        );
    }

    /// The kind vocabulary is CHECK-locked; anything else is rejected (D-05:
    /// every auth event is recorded, and only with a known kind).
    #[tokio::test]
    async fn auth_events_check_rejects_unknown_kind() {
        let s = st().await;
        let bad = sqlx::query("INSERT INTO auth_events (kind) VALUES ('bogus')")
            .execute(&s.pool)
            .await;
        assert!(bad.is_err(), "kind CHECK must reject 'bogus'");
        for kind in ["link", "provision", "deny", "demote", "group_sync"] {
            sqlx::query("INSERT INTO auth_events (kind) VALUES (?)")
                .bind(kind)
                .execute(&s.pool)
                .await
                .unwrap_or_else(|e| panic!("vocab kind '{kind}' must be accepted: {e}"));
        }
    }

    #[tokio::test]
    async fn identity_link_roundtrip() {
        let s = st().await;
        s.create_user("sso-user@example.com", "pw", "reader")
            .await
            .unwrap();
        let (uid,): (i64,) =
            sqlx::query_as("SELECT id FROM users WHERE email = 'sso-user@example.com'")
                .fetch_one(&s.pool)
                .await
                .unwrap();
        assert!(
            s.link_identity("oidc", "https://idp.example.com/", "sub-42", uid)
                .await
                .unwrap(),
            "first link inserts"
        );
        let back = s
            .user_by_provider_iss_sub("oidc", "https://idp.example.com/", "sub-42")
            .await
            .unwrap()
            .expect("identity resolves to the user");
        assert_eq!(
            back,
            (
                uid,
                "sso-user@example.com".to_string(),
                "reader".to_string()
            )
        );
        let fwd = s
            .identity_for_user(uid)
            .await
            .unwrap()
            .expect("forward lookup");
        assert_eq!(
            fwd,
            (
                "oidc".to_string(),
                "https://idp.example.com/".to_string(),
                "sub-42".to_string()
            ),
            "both directions agree"
        );
    }

    /// A second link of the same (provider, iss, sub) is ignored, not an
    /// error, and never duplicates the row (T-17-02).
    #[tokio::test]
    async fn identity_unique_conflict_is_ignored() {
        let s = st().await;
        s.create_user("dup@example.com", "pw", "reader")
            .await
            .unwrap();
        let (uid,): (i64,) = sqlx::query_as("SELECT id FROM users WHERE email = 'dup@example.com'")
            .fetch_one(&s.pool)
            .await
            .unwrap();
        assert!(
            s.link_identity("oidc", "iss", "sub", uid).await.unwrap(),
            "first link true"
        );
        assert!(
            !s.link_identity("oidc", "iss", "sub", uid).await.unwrap(),
            "duplicate link returns false (INSERT OR IGNORE)"
        );
        let (n,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM user_identities")
            .fetch_one(&s.pool)
            .await
            .unwrap();
        assert_eq!(n, 1, "exactly one row");
    }

    #[tokio::test]
    async fn identity_for_user_none_when_unlinked() {
        let s = st().await;
        s.create_user("plain@example.com", "pw", "reader")
            .await
            .unwrap();
        let (uid,): (i64,) =
            sqlx::query_as("SELECT id FROM users WHERE email = 'plain@example.com'")
                .fetch_one(&s.pool)
                .await
                .unwrap();
        assert!(
            s.identity_for_user(uid).await.unwrap().is_none(),
            "password-only account has no identity row"
        );
    }

    /// log_auth_event inserts with defaults; prune_auth_events removes only
    /// rows beyond the 90-day window (mirrors prune_access_log).
    #[tokio::test]
    async fn log_auth_event_and_prune_window() {
        let s = st().await;
        s.log_auth_event("link", "a@x.fr", "https://idp/", "sub-1", "admin_match")
            .await
            .unwrap();
        // One row 91 days old — beyond the retention window.
        sqlx::query(
            "INSERT INTO auth_events (kind, actor_email, ts) \
             VALUES ('deny', 'old@x.fr', datetime('now', '-91 days'))",
        )
        .execute(&s.pool)
        .await
        .unwrap();

        let removed = s.prune_auth_events().await.unwrap();
        assert_eq!(removed, 1, "only the out-of-window row is pruned");

        let remaining: Vec<(String,)> = sqlx::query_as("SELECT actor_email FROM auth_events")
            .fetch_all(&s.pool)
            .await
            .unwrap();
        assert_eq!(remaining, vec![("a@x.fr".to_string(),)]);

        // Idempotent: a second prune deletes nothing.
        assert_eq!(s.prune_auth_events().await.unwrap(), 0);
    }

    // ---------- Phase 17 / PLAN 17-03 Task 1: normalized lookup + placeholder provisioning ----------

    /// D-12: SSO email matching is case-insensitive via `LOWER(email) = ?` —
    /// both directions (mixed-case stored / lowercase query and vice versa).
    #[tokio::test]
    async fn user_by_email_normalized_matches_case_insensitively() {
        let s = st().await;
        s.create_user("User@X.com", "pw", "reader").await.unwrap();
        // Mixed-case stored row found by the normalized (lowercase) query.
        let hit = s.user_by_email_normalized("user@x.com").await.unwrap();
        let (id, email, role) = hit.expect("mixed-case stored row found by lowercase query");
        assert_eq!(email, "User@X.com", "row returned verbatim as stored");
        assert_eq!(role, "reader");
        assert!(id > 0);
        // Lowercase stored row found by a mixed-case query (LOWER covers both).
        s.create_user("lower@y.com", "pw", "reader").await.unwrap();
        assert!(s
            .user_by_email_normalized("LOWER@Y.COM")
            .await
            .unwrap()
            .is_some());
        // Unknown email misses.
        assert!(s
            .user_by_email_normalized("nobody@x.com")
            .await
            .unwrap()
            .is_none());
    }

    /// Surrounding whitespace never defeats the lookup (helper is idempotent
    /// over already-normalized input: trim + to_ascii_lowercase again is a no-op).
    #[tokio::test]
    async fn user_by_email_normalized_trims() {
        let s = st().await;
        s.create_user("trim@x.com", "pw", "reader").await.unwrap();
        assert!(s
            .user_by_email_normalized("  trim@x.com  ")
            .await
            .unwrap()
            .is_some());
    }

    /// Provisioned account: role reader + the same `free` plan-group auto-join
    /// `create_user` performs (PATTERNS §5).
    #[tokio::test]
    async fn create_user_without_password_inserts_reader() {
        let s = st().await;
        s.ensure_builtin_groups().await.unwrap();
        s.create_user_without_password("prov@x.com", "reader")
            .await
            .unwrap();
        let row: Option<(String,)> =
            sqlx::query_as("SELECT role FROM users WHERE email = 'prov@x.com'")
                .fetch_optional(&s.pool)
                .await
                .unwrap();
        assert_eq!(row.map(|r| r.0).as_deref(), Some("reader"));
        let (n,): (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM group_members m \
             JOIN groups g ON g.id = m.group_id \
             JOIN users u ON u.id = m.user_id \
             WHERE g.name = 'free' AND u.email = 'prov@x.com'",
        )
        .fetch_one(&s.pool)
        .await
        .unwrap();
        assert_eq!(n, 1, "free plan group auto-joined like create_user");
    }

    /// Provisioning is reader-only (D-04): any other role is refused and
    /// creates no row (T-17-12).
    #[tokio::test]
    async fn create_user_without_password_rejects_non_reader() {
        let s = st().await;
        assert!(s
            .create_user_without_password("evil@x.com", "admin")
            .await
            .is_err());
        let (n,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM users WHERE email = 'evil@x.com'")
            .fetch_one(&s.pool)
            .await
            .unwrap();
        assert_eq!(n, 0, "refused role creates no account");
    }

    /// The bcrypt placeholder is a random 2x-uuid-v4 string: no human- or
    /// IdP-guessable password verifies, and two provisions differ (T-17-13).
    #[tokio::test]
    async fn create_user_without_password_placeholder_is_unguessable() {
        let s = st().await;
        s.create_user_without_password("guess@x.com", "reader")
            .await
            .unwrap();
        for pw in ["", "password", "guess@x.com", "changeme"] {
            assert!(
                s.verify_login("guess@x.com", pw).await.unwrap().is_none(),
                "password login must fail for {pw:?}"
            );
        }
        s.create_user_without_password("guess2@x.com", "reader")
            .await
            .unwrap();
        let (h1,): (String,) =
            sqlx::query_as("SELECT password_hash FROM users WHERE email = 'guess@x.com'")
                .fetch_one(&s.pool)
                .await
                .unwrap();
        let (h2,): (String,) =
            sqlx::query_as("SELECT password_hash FROM users WHERE email = 'guess2@x.com'")
                .fetch_one(&s.pool)
                .await
                .unwrap();
        assert_ne!(h1, h2, "placeholder hashes differ per user");
    }
}

// ---------- Phase 17 / PLAN 17-04 Task 1: reversed group-membership queries (D-09) ----------

#[cfg(test)]
mod group_sync_store_tests {
    use super::*;

    async fn st() -> Store {
        Store::connect_memory().await.expect("store")
    }

    #[tokio::test]
    async fn group_memberships_for_user_roundtrip() {
        let s = st().await;
        s.create_user("member@x.com", "pw", "reader").await.unwrap();
        let uid = s.user_id_for("member@x.com").await.unwrap().unwrap();
        let zeta = s.create_group("zeta").await.unwrap();
        let alpha = s.create_group("alpha").await.unwrap();
        s.add_group_member(zeta, "member@x.com").await.unwrap();
        s.add_group_member(alpha, "member@x.com").await.unwrap();
        let mut got = s.group_memberships_for_user(uid).await.unwrap();
        assert_eq!(
            got,
            vec![(alpha, "alpha".to_string()), (zeta, "zeta".to_string())],
            "both memberships present, sorted by name"
        );
        s.remove_group_member(alpha, "member@x.com").await.unwrap();
        got = s.group_memberships_for_user(uid).await.unwrap();
        assert_eq!(got, vec![(zeta, "zeta".to_string())], "removal reflected");
    }

    #[tokio::test]
    async fn group_memberships_for_user_empty_for_new_user() {
        let s = st().await;
        s.create_user("fresh@x.com", "pw", "reader").await.unwrap();
        let uid = s.user_id_for("fresh@x.com").await.unwrap().unwrap();
        assert!(s.group_memberships_for_user(uid).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn group_id_for_name_known_and_unknown() {
        let s = st().await;
        let g = s.create_group("writers").await.unwrap();
        assert_eq!(s.group_id_for_name("writers").await.unwrap(), Some(g));
        assert_eq!(s.group_id_for_name("ghost").await.unwrap(), None);
    }
}

// ---------- Phase 18 / PLAN 18-02: okf_json persistence (OKF-01, D-03) ----------

#[cfg(test)]
mod okf_store_tests {
    use super::*;
    use sqlx::Row;

    async fn st() -> Store {
        Store::connect_memory().await.expect("store")
    }

    const SAMPLE: &str = r#"{"version":"0.2","concepts":3,"total":3,"has_index":true,"has_log":false,"scanned_at":1762400000}"#;

    /// Migration 0013 shape: `vaults.okf_json` exists and is nullable
    /// (NULL = never scanned, D-03).
    #[tokio::test]
    async fn okf_migration_adds_column() {
        let s = st().await;
        let row = sqlx::query("PRAGMA table_info(vaults)")
            .fetch_all(&s.pool)
            .await
            .unwrap()
            .into_iter()
            .find(|r| r.get::<String, _>("name") == "okf_json")
            .expect("vaults.okf_json column exists (migration 0013)");
        assert_eq!(
            row.get::<i64, _>("notnull"),
            0,
            "okf_json must be nullable (NULL = never scanned)"
        );
    }

    #[tokio::test]
    async fn vault_okf_roundtrip() {
        let s = st().await;
        s.seed_vault("okfrt", "OkfRt", Path::new("/tmp/okfrt/book"))
            .await
            .unwrap();
        s.set_vault_okf("okfrt", SAMPLE).await.unwrap();
        assert_eq!(s.vault_okf("okfrt").await.unwrap().as_deref(), Some(SAMPLE));
    }

    #[tokio::test]
    async fn vault_okf_none_when_never_scanned() {
        let s = st().await;
        s.seed_vault("okfnew", "OkfNew", Path::new("/tmp/okfnew/book"))
            .await
            .unwrap();
        assert_eq!(s.vault_okf("okfnew").await.unwrap(), None);
    }

    /// Unknown slug collapses to the same `None` as never-scanned — no
    /// existence leak (T-18-04, same rule as api::source_dir).
    #[tokio::test]
    async fn vault_okf_none_for_unknown_slug() {
        let s = st().await;
        assert_eq!(s.vault_okf("ghost-vault").await.unwrap(), None);
    }

    /// Second write replaces the first (refresh re-scan semantics).
    #[tokio::test]
    async fn set_vault_okf_overwrites_previous() {
        let s = st().await;
        s.seed_vault("okfover", "OkfOver", Path::new("/tmp/okfover/book"))
            .await
            .unwrap();
        s.set_vault_okf("okfover", SAMPLE).await.unwrap();
        let newer = r#"{"version":"0.1","concepts":1,"total":2,"has_index":false,"has_log":false,"scanned_at":1762500000}"#;
        s.set_vault_okf("okfover", newer).await.unwrap();
        assert_eq!(
            s.vault_okf("okfover").await.unwrap().as_deref(),
            Some(newer)
        );
    }
}

// ---------- Phase 22 / PLAN 22-01: vault-ops storage (OPS-01, OPS-02) ----------

#[cfg(test)]
mod vault_ops_tests {
    use super::*;
    use sqlx::Row;

    async fn st() -> Store {
        Store::connect_memory().await.expect("store")
    }

    /// Migration 0015 shape: four nullable `vaults` columns exist, additive
    /// only (D-02 / D-10) — NULL means "never set / never scanned".
    #[tokio::test]
    async fn vault_ops_migration_adds_columns() {
        let s = st().await;
        let rows = sqlx::query("PRAGMA table_info(vaults)")
            .fetch_all(&s.pool)
            .await
            .unwrap();
        for col in [
            "auto_refresh_secs",
            "last_auto_refresh",
            "last_auto_refresh_error",
            "dead_links_json",
        ] {
            let row = rows
                .iter()
                .find(|r| r.get::<String, _>("name") == col)
                .unwrap_or_else(|| panic!("vaults.{col} column must exist (migration 0015)"));
            assert_eq!(
                row.get::<i64, _>("notnull"),
                0,
                "vaults.{col} must be nullable (additive-only, T-22-01)"
            );
        }
    }

    #[tokio::test]
    async fn auto_refresh_secs_roundtrips() {
        let s = st().await;
        s.seed_vault("arrt", "Arrt", Path::new("/tmp/arrt/book"))
            .await
            .unwrap();
        assert_eq!(
            s.auto_refresh_secs("arrt").await.unwrap(),
            None,
            "default is disabled (D-02)"
        );
        s.set_auto_refresh_secs("arrt", Some(1800)).await.unwrap();
        assert_eq!(s.auto_refresh_secs("arrt").await.unwrap(), Some(1800));
        s.set_auto_refresh_secs("arrt", None).await.unwrap();
        assert_eq!(
            s.auto_refresh_secs("arrt").await.unwrap(),
            None,
            "None re-disables (D-02)"
        );
    }

    #[tokio::test]
    async fn mark_auto_refresh_ok_advances_and_clears_error() {
        let s = st().await;
        s.seed_vault("arok", "Arok", Path::new("/tmp/arok/book"))
            .await
            .unwrap();
        // Seed a failure state + a back-dated last success via raw SQL.
        sqlx::query(
            "UPDATE vaults
             SET last_auto_refresh = '2000-01-01 00:00:00',
                 last_auto_refresh_error = 'boom'
             WHERE slug = ?",
        )
        .bind("arok")
        .execute(&s.pool)
        .await
        .unwrap();
        s.mark_auto_refresh_ok("arok").await.unwrap();
        let last = s
            .last_auto_refresh("arok")
            .await
            .unwrap()
            .expect("server clock stamps the success");
        assert!(
            last.as_str() > "2000-01-01 00:00:00",
            "must advance past the back-date, got {last}"
        );
        assert_eq!(
            s.last_auto_refresh_error("arok").await.unwrap(),
            None,
            "success clears the previous error (D-06)"
        );
    }

    #[tokio::test]
    async fn set_auto_refresh_error_clips_to_500() {
        let s = st().await;
        s.seed_vault("arerr", "Arerr", Path::new("/tmp/arerr/book"))
            .await
            .unwrap();
        // 5000 ASCII chars → at most 500 stored (T-22-03).
        let long = "x".repeat(5000);
        s.set_auto_refresh_error("arerr", &long).await.unwrap();
        let got = s.last_auto_refresh_error("arerr").await.unwrap().unwrap();
        assert_eq!(got.chars().count(), 500, "clipped to 500 chars");
        // Multi-byte boundary: a byte-slice clip could split the codepoint.
        let tricky = "a".repeat(499) + "é" + &"b".repeat(4500);
        s.set_auto_refresh_error("arerr", &tricky).await.unwrap();
        let got = s.last_auto_refresh_error("arerr").await.unwrap().unwrap();
        assert_eq!(
            got,
            "a".repeat(499) + "é",
            "clip is char-safe, never mid-codepoint"
        );
        // An error never advances last_auto_refresh (D-06): retries next tick.
        assert_eq!(s.last_auto_refresh("arerr").await.unwrap(), None);
    }

    #[tokio::test]
    async fn auto_refresh_due_slugs_semantics() {
        let s = st().await;
        for (slug, path) in [
            ("due-a", "/tmp/due-a/book"),
            ("due-b", "/tmp/due-b/book"),
            ("due-c", "/tmp/due-c/book"),
            ("due-d", "/tmp/due-d/book"),
            ("due-e", "/tmp/due-e/book"),
        ] {
            s.seed_vault(slug, slug, Path::new(path)).await.unwrap();
        }
        // A: opted in, never ran → due.
        s.set_auto_refresh_secs("due-a", Some(60)).await.unwrap();
        // B: opted in, ran just now → not due.
        s.set_auto_refresh_secs("due-b", Some(60)).await.unwrap();
        sqlx::query("UPDATE vaults SET last_auto_refresh = datetime('now') WHERE slug = ?")
            .bind("due-b")
            .execute(&s.pool)
            .await
            .unwrap();
        // C: never opted in (NULL) → never due.
        // D: opted out (0) → never due (D-02: enabled <=> secs > 0).
        s.set_auto_refresh_secs("due-d", Some(0)).await.unwrap();
        // E: opted in, last ran in 2000 → due.
        s.set_auto_refresh_secs("due-e", Some(60)).await.unwrap();
        sqlx::query("UPDATE vaults SET last_auto_refresh = '2000-01-01 00:00:00' WHERE slug = ?")
            .bind("due-e")
            .execute(&s.pool)
            .await
            .unwrap();

        assert_eq!(
            s.auto_refresh_due_slugs().await.unwrap(),
            vec!["due-a".to_string(), "due-e".to_string()],
            "exactly the opted-in, due slugs, ordered (D-04)"
        );
    }

    /// dead_links_json mirrors the okf_json pattern exactly (D-10): opaque
    /// TEXT blob, NULL = never scanned, round-trips verbatim.
    #[tokio::test]
    async fn vault_dead_links_roundtrips() {
        let s = st().await;
        s.seed_vault("dlrt", "Dlrt", Path::new("/tmp/dlrt/book"))
            .await
            .unwrap();
        assert_eq!(
            s.vault_dead_links("dlrt").await.unwrap(),
            None,
            "default is never-scanned (D-10)"
        );
        let report = r#"{"scanned_at":1762400000,"total":1,"links":[{"target":"a/b","page":"p","kind":"missing"}]}"#;
        s.set_vault_dead_links("dlrt", report).await.unwrap();
        assert_eq!(
            s.vault_dead_links("dlrt").await.unwrap().as_deref(),
            Some(report),
            "blob round-trips verbatim (serde validates at read sites, D-10)"
        );
    }

    /// Additive-migration integrity (T-22-01): on one vault, okf_json,
    /// dead_links_json and auto_refresh_secs coexist — writing one never
    /// nulls the others, and pre-Phase-22 okf_json rows survive untouched.
    #[tokio::test]
    async fn vault_dead_links_columns_are_independent() {
        let s = st().await;
        s.seed_vault("indep", "Indep", Path::new("/tmp/indep/book"))
            .await
            .unwrap();
        let okf = r#"{"version":"0.2","concepts":1,"total":1,"has_index":true,"has_log":false,"scanned_at":1762300000}"#;
        let dead = r#"{"scanned_at":1762400000,"total":0,"links":[]}"#;
        s.set_vault_okf("indep", okf).await.unwrap();
        s.set_vault_dead_links("indep", dead).await.unwrap();
        s.set_auto_refresh_secs("indep", Some(3600)).await.unwrap();
        assert_eq!(s.vault_okf("indep").await.unwrap().as_deref(), Some(okf));
        assert_eq!(
            s.vault_dead_links("indep").await.unwrap().as_deref(),
            Some(dead)
        );
        assert_eq!(s.auto_refresh_secs("indep").await.unwrap(), Some(3600));
        // Overwrite one column only → the other two are untouched.
        let dead2 = r#"{"scanned_at":1762500000,"total":2,"links":[]}"#;
        s.set_vault_dead_links("indep", dead2).await.unwrap();
        assert_eq!(s.vault_okf("indep").await.unwrap().as_deref(), Some(okf));
        assert_eq!(s.auto_refresh_secs("indep").await.unwrap(), Some(3600));
        assert_eq!(
            s.vault_dead_links("indep").await.unwrap().as_deref(),
            Some(dead2)
        );
    }
}

/// Migration 0017 (site_branding): singleton branding parameters.
/// SQL-shape tests only — no product code added (GSD targeted task).
#[cfg(test)]
mod site_branding_tests {
    use super::*;

    async fn st() -> Store {
        Store::connect_memory().await.expect("store")
    }

    /// Fresh base: the table exists but holds no singleton row —
    /// absence of row means current default values (retrocompatible).
    #[tokio::test]
    async fn branding_fresh_base_has_no_singleton_row() {
        let s = st().await;
        let rows: Vec<(i64,)> = sqlx::query_as("SELECT id FROM site_branding")
            .fetch_all(&s.pool)
            .await
            .unwrap();
        assert!(
            rows.is_empty(),
            "a new base must start without a site_branding row"
        );
    }

    /// Insert id=1 with NULL logo: logo_position defaults to 'left'.
    #[tokio::test]
    async fn branding_insert_id1_null_logo_defaults_left() {
        let s = st().await;
        sqlx::query("INSERT INTO site_branding (id) VALUES (1)")
            .execute(&s.pool)
            .await
            .unwrap();
        let (position, data, mime): (String, Option<Vec<u8>>, Option<String>) = sqlx::query_as(
            "SELECT logo_position, logo_data, logo_mime \
                 FROM site_branding WHERE id = 1",
        )
        .fetch_one(&s.pool)
        .await
        .unwrap();
        assert_eq!(position, "left", "default position must be 'left'");
        assert!(data.is_none(), "logo_data must stay NULL");
        assert!(mime.is_none(), "logo_mime must stay NULL");
    }

    /// Colors are NULL by default and round-trip through UPDATE/SELECT.
    #[tokio::test]
    async fn branding_colors_read_and_update() {
        let s = st().await;
        sqlx::query("INSERT INTO site_branding (id) VALUES (1)")
            .execute(&s.pool)
            .await
            .unwrap();
        let defaults: (Option<String>, Option<String>, Option<String>) = sqlx::query_as(
            "SELECT background_color, foreground_color, accent_color \
             FROM site_branding WHERE id = 1",
        )
        .fetch_one(&s.pool)
        .await
        .unwrap();
        assert_eq!(defaults, (None, None, None), "colors default to NULL");

        sqlx::query(
            "UPDATE site_branding SET background_color = '#112233', \
             foreground_color = '#eeeeee', accent_color = '#cc0000' WHERE id = 1",
        )
        .execute(&s.pool)
        .await
        .unwrap();
        let got: (String, String, String) = sqlx::query_as(
            "SELECT background_color, foreground_color, accent_color \
             FROM site_branding WHERE id = 1",
        )
        .fetch_one(&s.pool)
        .await
        .unwrap();
        assert_eq!(
            got,
            (
                "#112233".to_string(),
                "#eeeeee".to_string(),
                "#cc0000".to_string()
            ),
            "updated colors must read back verbatim"
        );
    }

    /// The singleton CHECK (id = 1) rejects any other id.
    #[tokio::test]
    async fn branding_rejects_id2() {
        let s = st().await;
        let rejected = sqlx::query("INSERT INTO site_branding (id) VALUES (2)")
            .execute(&s.pool)
            .await;
        assert!(rejected.is_err(), "CHECK (id = 1) must reject id=2");
    }

    /// logo_position is restricted to 'left' / 'right'.
    #[tokio::test]
    async fn branding_rejects_invalid_position() {
        let s = st().await;
        let rejected =
            sqlx::query("INSERT INTO site_branding (id, logo_position) VALUES (1, 'center')")
                .execute(&s.pool)
                .await;
        assert!(
            rejected.is_err(),
            "CHECK must reject positions outside left/right"
        );
        // 'right' is accepted.
        sqlx::query("INSERT INTO site_branding (id, logo_position) VALUES (1, 'right')")
            .execute(&s.pool)
            .await
            .unwrap();
    }

    /// Logo pair integrity: data and mime must be both NULL or both set.
    #[tokio::test]
    async fn branding_rejects_incomplete_logo() {
        let s = st().await;
        // Data without mime.
        let rejected =
            sqlx::query("INSERT INTO site_branding (id, logo_data) VALUES (1, x'89504e47')")
                .execute(&s.pool)
                .await;
        assert!(
            rejected.is_err(),
            "logo_data without logo_mime must be rejected"
        );
        // Mime without data.
        let rejected =
            sqlx::query("INSERT INTO site_branding (id, logo_mime) VALUES (1, 'image/png')")
                .execute(&s.pool)
                .await;
        assert!(
            rejected.is_err(),
            "logo_mime without logo_data must be rejected"
        );
        // Complete pair is accepted.
        sqlx::query(
            "INSERT INTO site_branding (id, logo_data, logo_mime) \
             VALUES (1, x'89504e47', 'image/png')",
        )
        .execute(&s.pool)
        .await
        .unwrap();
    }

    /// site_language defaults to 'en', accepts fr/en/es/de, rejects anything else.
    #[tokio::test]
    async fn site_language_default_and_constraints() {
        let s = st().await;
        let (count,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM site_branding")
            .fetch_one(&s.pool)
            .await
            .unwrap();
        assert_eq!(count, 0, "a new base must start with no site_branding row");

        sqlx::query("INSERT INTO site_branding (id) VALUES (1)")
            .execute(&s.pool)
            .await
            .unwrap();
        let (lang,): (String,) =
            sqlx::query_as("SELECT site_language FROM site_branding WHERE id = 1")
                .fetch_one(&s.pool)
                .await
                .unwrap();
        assert_eq!(lang, "en", "site_language must default to 'en'");

        for code in ["fr", "en", "es", "de"] {
            sqlx::query("UPDATE site_branding SET site_language = ? WHERE id = 1")
                .bind(code)
                .execute(&s.pool)
                .await
                .unwrap();
            let (got,): (String,) =
                sqlx::query_as("SELECT site_language FROM site_branding WHERE id = 1")
                    .fetch_one(&s.pool)
                    .await
                    .unwrap();
            assert_eq!(got, code, "site_language must round-trip '{code}'");
        }

        let rejected = sqlx::query("UPDATE site_branding SET site_language = ? WHERE id = 1")
            .bind("xx")
            .execute(&s.pool)
            .await;
        assert!(rejected.is_err(), "CHECK must reject 'xx'");
        let (lang,): (String,) =
            sqlx::query_as("SELECT site_language FROM site_branding WHERE id = 1")
                .fetch_one(&s.pool)
                .await
                .unwrap();
        assert_eq!(
            lang, "de",
            "a rejected UPDATE must leave the old value intact"
        );
    }

    #[tokio::test]
    async fn branding_revision_migration_preserves_existing_row() {
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        for migration in [
            include_str!("../migrations/0017_site_branding.sql"),
            include_str!("../migrations/0018_site_name.sql"),
            include_str!("../migrations/0019_site_language.sql"),
        ] {
            sqlx::raw_sql(migration).execute(&pool).await.unwrap();
        }
        sqlx::query("INSERT INTO site_branding (id, site_name, site_language, logo_position, logo_data, logo_mime, background_color, foreground_color, accent_color) VALUES (1, 'Avant', 'fr', 'right', x'89504e47', 'image/png', '#112233', '#445566', '#778899')")
            .execute(&pool).await.unwrap();
        sqlx::raw_sql(include_str!(
            "../migrations/0020_site_branding_revision.sql"
        ))
        .execute(&pool)
        .await
        .unwrap();
        let row: (String, String, String, i64) = sqlx::query_as(
            "SELECT site_name, site_language, logo_position, revision FROM site_branding WHERE id = 1",
        ).fetch_one(&pool).await.unwrap();
        assert_eq!(row, ("Avant".into(), "fr".into(), "right".into(), 0));
        assert!(
            sqlx::query("UPDATE site_branding SET revision = -1 WHERE id = 1")
                .execute(&pool)
                .await
                .is_err()
        );
        let store = Store { pool: pool.clone() };
        let before = store.get_site_branding().await.unwrap().unwrap();
        assert_eq!(
            before.logo_data.as_deref(),
            Some(&[0x89, 0x50, 0x4e, 0x47][..])
        );
        assert_eq!(before.logo_mime.as_deref(), Some("image/png"));
        assert_eq!(before.background_color.as_deref(), Some("#112233"));
        assert_eq!(before.foreground_color.as_deref(), Some("#445566"));
        assert_eq!(before.accent_color.as_deref(), Some("#778899"));
        let first = SiteBranding {
            site_name: "First".into(),
            ..before.clone()
        };
        let second = SiteBranding {
            site_name: "Second".into(),
            ..before.clone()
        };
        let (a, b) = tokio::join!(
            store.save_site_branding_if_revision(&first, 0),
            store.save_site_branding_if_revision(&second, 0),
        );
        let (a, b) = (a.unwrap(), b.unwrap());
        assert_ne!(a, b, "only one writer may update the migrated row");
        let saved = store.get_site_branding().await.unwrap().unwrap();
        assert_eq!(saved.revision, 1);
        assert_eq!(saved.logo_data, before.logo_data);
        assert_eq!(saved.logo_mime, before.logo_mime);
        assert_eq!(saved.background_color, before.background_color);
        assert_eq!(saved.foreground_color, before.foreground_color);
        assert_eq!(saved.accent_color, before.accent_color);
    }

    #[tokio::test]
    async fn branding_revision_concurrent_writes_have_one_winner() {
        let s = st().await;
        assert!(s.get_site_branding().await.unwrap().is_none());
        let first = SiteBranding {
            site_name: "First".into(),
            logo_position: "left".into(),
            ..Default::default()
        };
        let second = SiteBranding {
            site_name: "Second".into(),
            logo_position: "left".into(),
            ..Default::default()
        };
        let (a, b) = tokio::join!(
            s.save_site_branding_if_revision(&first, 0),
            s.save_site_branding_if_revision(&second, 0),
        );
        let (a, b) = (a.unwrap(), b.unwrap());
        assert_ne!(a, b, "only one writer may succeed at the same revision");
        let saved = s.get_site_branding().await.unwrap().unwrap();
        assert_eq!(saved.revision, 1);
        assert_eq!(saved.site_name, if a { "First" } else { "Second" });
        assert!(!s.save_site_branding_if_revision(&second, 0).await.unwrap());
        let saved_again = s.get_site_branding().await.unwrap().unwrap();
        assert_eq!(saved_again.site_name, saved.site_name);
        assert_eq!(saved_again.revision, saved.revision);
        let (count,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM site_branding")
            .fetch_one(&s.pool)
            .await
            .unwrap();
        assert_eq!(count, 1);
    }

    #[tokio::test]
    async fn branding_revision_legacy_writer_across_file_backed_pools() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "morinet-branding-revision-{}-{unique}",
            std::process::id()
        ));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("fixture.db");
        let first = Store::connect(&path).await.unwrap();
        let second = Store::connect(&path).await.unwrap();
        sqlx::query(
            "INSERT INTO site_branding (id, site_name, logo_position) VALUES (1, 'Before', 'left')",
        )
        .execute(&first.pool)
        .await
        .unwrap();
        let stale = second.get_site_branding().await.unwrap().unwrap();
        assert_eq!(stale.revision, 1);
        sqlx::query("UPDATE site_branding SET site_name = 'After' WHERE id = 1")
            .execute(&first.pool)
            .await
            .unwrap();
        assert!(!second
            .save_site_branding_if_revision(&stale, stale.revision)
            .await
            .unwrap());
        let saved = second.get_site_branding().await.unwrap().unwrap();
        assert_eq!((saved.site_name.as_str(), saved.revision), ("After", 2));
        first.pool.close().await;
        second.pool.close().await;
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Migration 0019 must preserve an existing row: site_name and logo_position
    /// stay untouched, site_language gets the default 'en'.
    #[tokio::test]
    async fn site_language_migration_preserves_existing_row() {
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::raw_sql(include_str!("../migrations/0017_site_branding.sql"))
            .execute(&pool)
            .await
            .unwrap();
        sqlx::raw_sql(include_str!("../migrations/0018_site_name.sql"))
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO site_branding (id, site_name, logo_position) VALUES (1, 'Avant', 'right')",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::raw_sql(include_str!("../migrations/0019_site_language.sql"))
            .execute(&pool)
            .await
            .unwrap();
        let (site_name, logo_position, site_language): (String, String, String) = sqlx::query_as(
            "SELECT site_name, logo_position, site_language FROM site_branding WHERE id = 1",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            (
                site_name.as_str(),
                logo_position.as_str(),
                site_language.as_str()
            ),
            ("Avant", "right", "en"),
            "migration 0019 must preserve existing values and default site_language to 'en'"
        );
    }

    #[tokio::test]
    async fn branding_revision_overflow_fails_closed() {
        let s = st().await;
        sqlx::query(
            "INSERT INTO site_branding (id, logo_position, revision) VALUES (1, 'left', ?)",
        )
        .bind(i64::MAX)
        .execute(&s.pool)
        .await
        .unwrap();
        let saved = s.get_site_branding().await.unwrap().unwrap();
        assert!(s
            .save_site_branding_if_revision(&saved, i64::MAX)
            .await
            .is_err());
        let row: (i64, String) =
            sqlx::query_as("SELECT revision, typeof(revision) FROM site_branding WHERE id = 1")
                .fetch_one(&s.pool)
                .await
                .unwrap();
        assert_eq!(row, (i64::MAX, "integer".to_owned()));
        // A legacy UPDATE that does not touch revision at i64::MAX must fail
        // closed: the trigger's revision + 1 overflows to REAL and the CHECK
        // rejects the whole statement atomically.
        let legacy = sqlx::query("UPDATE site_branding SET site_name = 'Legacy' WHERE id = 1")
            .execute(&s.pool)
            .await;
        assert!(
            legacy.is_err(),
            "legacy UPDATE at revision = i64::MAX must be rejected"
        );
        let row: (i64, String) =
            sqlx::query_as("SELECT revision, typeof(revision) FROM site_branding WHERE id = 1")
                .fetch_one(&s.pool)
                .await
                .unwrap();
        assert_eq!(row, (i64::MAX, "integer".to_owned()));
    }

    /// Legacy writers (raw SQL that never touches `revision`) must still
    /// advance the revision, otherwise stale optimistic-concurrency saves
    /// would be accepted.
    #[tokio::test]
    async fn branding_revision_legacy_writers_advance_revision() {
        let s = st().await;
        sqlx::query(
            "INSERT INTO site_branding (id, site_name, logo_position) VALUES (1, 'Old', 'left')",
        )
        .execute(&s.pool)
        .await
        .unwrap();
        let ancienne_valeur = s.get_site_branding().await.unwrap().unwrap();
        assert_eq!(ancienne_valeur.revision, 1);
        assert_eq!(ancienne_valeur.site_name, "Old");
        sqlx::query("UPDATE site_branding SET site_name = 'New' WHERE id = 1")
            .execute(&s.pool)
            .await
            .unwrap();
        let current = s.get_site_branding().await.unwrap().unwrap();
        assert_eq!(current.revision, 2);
        assert_eq!(current.site_name, "New");
        assert!(
            !s.save_site_branding_if_revision(&ancienne_valeur, 1)
                .await
                .unwrap(),
            "saving with the stale revision 1 must be rejected"
        );
        let after = s.get_site_branding().await.unwrap().unwrap();
        assert_eq!(after.site_name, "New", "rejected save must keep 'New'");
        assert_eq!(after.revision, 2);
        // A legacy UPSERT (INSERT ... ON CONFLICT DO UPDATE) must advance the
        // revision too: the UPDATE branch leaves revision untouched, so the
        // trigger bumps it from 2 to 3.
        sqlx::query(
            "INSERT INTO site_branding (id, site_name, logo_position) VALUES (1, 'Upsert', 'left') \
             ON CONFLICT(id) DO UPDATE SET site_name = excluded.site_name",
        )
        .execute(&s.pool)
        .await
        .unwrap();
        let upserted = s.get_site_branding().await.unwrap().unwrap();
        assert_eq!(upserted.revision, 3);
        assert_eq!(upserted.site_name, "Upsert");
    }
}
