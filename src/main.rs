//! MoriNet — CLI entry point.
//!
//! Phase 1 supports `morinet serve --config <path> [--vault <book-dir>]` to run the
//! HTTP server, plus `morinet init` (interactive; `--yes` for scripts) and
//! `morinet version`.

use std::io::{BufRead, IsTerminal, Write};
use std::path::PathBuf;

use clap::{Parser, Subcommand};
use morinet::{default_config, version};

#[derive(Parser, Debug)]
#[command(
    name = "morinet",
    version,
    about = "mdBook server that exposes an Obsidian second brain with auth, WebDAV and MCP",
    long_about = None,
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Print the MoriNet version
    Version,
    /// Generate an example config.toml
    Init {
        /// Output path for the example config (defaults to ./config.toml)
        #[arg(long, default_value = "./config.toml")]
        out: PathBuf,
        /// Overwrite existing file instead of refusing
        #[arg(long)]
        force: bool,
        /// Non-interactive: write the default config without prompting
        #[arg(long)]
        yes: bool,
    },
    /// Start the MoriNet HTTP server
    Serve {
        /// Path to the config.toml
        #[arg(long, default_value = "./config.toml")]
        config: PathBuf,
        /// Directory of a compiled mdbook (`book/`) to serve at /vault/
        #[arg(long)]
        vault: Option<PathBuf>,
    },
    /// Internal: mdBook preprocessor that strips OKF frontmatter at render
    /// time (invoked by `mdbook` via the docs vault's book.toml, D-05).
    #[command(name = "mdbook-okf-preprocessor", hide = true)]
    MdbookOkfPreprocessor {
        /// Trailing args from mdBook (`supports <renderer>` probe)
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();

    match cli.command {
        Some(Command::Version) => {
            println!("morinet {}", version());
        }
        Some(Command::Init { out, force, yes }) => {
            if out.exists() && !force {
                anyhow::bail!(
                    "{} already exists; pass --force to overwrite",
                    out.display()
                );
            }
            if yes {
                std::fs::write(&out, default_config())?;
                println!("Wrote example config to {}", out.display());
            } else {
                interactive_init(&out)?;
            }
        }
        Some(Command::Serve { config, vault }) => tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()?
            .block_on(serve(config, vault))?,
        Some(Command::MdbookOkfPreprocessor { args }) => {
            // mdBook first probes `<cmd> supports <renderer>`; exiting
            // non-zero here makes mdBook SILENTLY skip the preprocessor and
            // the frontmatter leaks with no error — always exit 0.
            if morinet::mdbook_preprocessor::is_supports_probe(&args) {
                return Ok(());
            }
            use std::io::{Read, Write};
            let mut input = Vec::new();
            std::io::stdin().read_to_end(&mut input)?;
            let out = morinet::mdbook_preprocessor::preprocess(&input)?;
            std::io::stdout().write_all(&out)?;
        }
        None => {
            println!("morinet {} — run `morinet --help` for usage", version());
        }
    }

    Ok(())
}

/// Interactive `morinet init`: prompt for port / data dir / admin email, read
/// the admin password masked via `rpassword` (re-prompting while empty), then
/// write a generated config.toml with an auto-generated cookie secret.
fn interactive_init(out: &std::path::Path) -> anyhow::Result<()> {
    let stdin = std::io::stdin();
    let mut reader = stdin.lock();
    let mut writer = std::io::stdout();
    let mut answers = morinet::init::prompt_answers(&mut reader, &mut writer)?;
    loop {
        // Masked prompt on a real TTY; when stdin is piped (tests/CI) fall
        // back to reading a line — rpassword needs /dev/tty and errors there.
        let password = if std::io::stdin().is_terminal() {
            rpassword::prompt_password("Admin password: ")?
        } else {
            write!(writer, "Admin password: ")?;
            writer.flush()?;
            let mut line = String::new();
            if reader.read_line(&mut line)? == 0 {
                anyhow::bail!("admin password required (stdin closed)");
            }
            line.trim_end_matches(['\r', '\n']).to_string()
        };
        if !password.is_empty() {
            answers.admin_password = password;
            break;
        }
        writeln!(writer, "Password must not be empty; try again.")?;
    }
    let secret = morinet::init::generate_cookie_secret();
    let cfg = morinet::init::generate_config(
        answers.port,
        &answers.data_dir,
        &answers.admin_email,
        &answers.admin_password,
        &secret,
    );
    std::fs::write(out, cfg)?;
    println!("Wrote example config to {}", out.display());
    println!(
        "Note: the file contains the bootstrap admin credentials in plaintext — chmod 600 advised."
    );
    Ok(())
}

async fn serve(config_path: PathBuf, vault: Option<PathBuf>) -> anyhow::Result<()> {
    let file_cfg = morinet::config::load_config(&config_path)?;
    let rt = morinet::config::resolve(file_cfg.clone(), vault.clone())?;
    let bind_addr = rt.bind_addr.clone();

    // Phase 2: SQLite store, bootstrap admin.
    let data_dir = std::path::PathBuf::from(&file_cfg.storage.data_dir);
    let store = morinet::store::Store::connect(&data_dir.join("morinet.db")).await?;
    store
        .ensure_admin(&rt.admin_email, &rt.admin_password)
        .await?;
    // Plan groups + default memberships (REQ-GRP-006/007): `free` (quota 2) /
    // `admin` (unlimited), every account in its default group at boot.
    store.ensure_builtin_groups().await?;
    store.ensure_default_memberships().await?;
    // Anti-lockout: if the instance has no admin left (e.g. the only admin was
    // demoted), create/promote the fallback `admin`/`admin` account.
    store.ensure_fallback_admin().await?;
    // REQ-VLT-011: 90-day retention sweep on the access log at every boot.
    store.prune_access_log().await?;
    // REQ-CHG-001: same 90-day window, same call site, for the wiki changes log.
    store.prune_vault_changes().await?;
    // Phase 17 (D-05): same window for the auth audit log — best-effort,
    // a failed prune must never abort boot.
    if let Err(e) = store.prune_auth_events().await {
        eprintln!("warning: prune_auth_events failed: {e}");
    }
    // Phase 19 (STAT-05): same 90-day window for the detailed logs — a failed
    // prune must never abort boot.
    if let Err(e) = store.prune_mcp_activity().await {
        eprintln!("warning: prune_mcp_activity failed: {e}");
    }
    if let Err(e) = store.prune_search_queries().await {
        eprintln!("warning: prune_search_queries failed: {e}");
    }
    // REQ-VLT-013: boot-seed the global "MoriNet Documentation" vault.
    // Warning-only: a missing mdbook or a failed build must never abort boot.
    if let Err(e) = morinet::docs_seed::seed_docs_vault(&data_dir, &store).await {
        eprintln!("warning: docs vault seed failed: {e}");
    }

    // Phase 3: resolve vault sources (local | github), sync + build + seed.
    use morinet::sources::{GitSource, LocalSource, VaultSource};
    let mut github_sources: Vec<(String, Box<dyn VaultSource>, String)> = Vec::new();

    if let Some(book_dir) = &vault {
        let src = LocalSource {
            path: book_dir.clone(),
        };
        let book = src.sync().and_then(|d| src.build(&d, "Demo vault"))?;
        store.seed_vault("demo", "Demo vault", &book).await?;
    } else {
        for entry in &file_cfg.vaults.entries {
            let result: anyhow::Result<PathBuf> = match entry.kind.as_str() {
                "local" => {
                    let src = LocalSource {
                        path: PathBuf::from(&entry.path),
                    };
                    src.sync().and_then(|d| src.build(&d, &entry.name))
                }
                "github" => {
                    let dest = data_dir.join("repos").join(&entry.slug);
                    let src = GitSource::github(entry.url.clone(), entry.token.clone(), dest);
                    src.sync().and_then(|d| src.build(&d, &entry.name))
                }
                other => anyhow::bail!("unknown vault kind '{other}' for '{}'", entry.slug),
            };
            match result {
                Ok(book_dir) => {
                    store
                        .seed_vault(&entry.slug, &entry.name, &book_dir)
                        .await?;
                    if entry.kind == "github" {
                        let dest = data_dir.join("repos").join(&entry.slug);
                        github_sources.push((
                            entry.slug.clone(),
                            Box::new(GitSource::github(
                                entry.url.clone(),
                                entry.token.clone(),
                                dest,
                            )),
                            entry.name.clone(),
                        ));
                    }
                }
                Err(e) => {
                    eprintln!("warning: vault '{}' failed to sync/build: {e}", entry.slug);
                }
            }
        }
    }

    // Phase 3: background periodic sync for github sources (default 300s).
    if !github_sources.is_empty() {
        let interval = file_cfg.vaults.sync_interval_secs.unwrap_or(300).max(10);
        let bg_store = store.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(interval)).await;
                for (slug, source, name) in &github_sources {
                    // Phase 22 (D-01): per-vault auto-refresh takes precedence —
                    // a vault that opted in (auto_refresh_secs > 0) is owned by
                    // the scheduler below; refreshing it here too would double
                    // the work. Lookup Err → proceed as today (a degraded DB
                    // fails seed_vault right after anyway).
                    let secs = bg_store.auto_refresh_secs(slug).await.unwrap_or(None);
                    if morinet::server::global_loop_skips(secs) {
                        continue;
                    }
                    match source.sync().and_then(|d| source.build(&d, name)) {
                        Ok(book_dir) => {
                            if let Err(e) = bg_store.seed_vault(slug, name, &book_dir).await {
                                eprintln!("background sync: seed '{}' failed: {e}", slug);
                            } else if let Err(e) =
                                morinet::server::record_okf_scan(&bg_store, slug, &book_dir).await
                            {
                                eprintln!("okf-scan: scan failed for {slug}: {e}");
                            }
                            // Phase 22 (D-09): keep the dead-links report fresh
                            // even when per-vault auto-refresh is opted in (the
                            // scheduler refreshes on its own cadence). Best-effort:
                            // a scan failure is logged, never fatal, and the
                            // previous report stays untouched.
                            if let Err(e) =
                                morinet::server::record_dead_links_scan(&bg_store, slug, &book_dir)
                                    .await
                            {
                                eprintln!("dead-links: scan failed for {slug}: {e}");
                            }
                        }
                        Err(e) => eprintln!("background sync '{}' failed: {e}", slug),
                    }
                }
            }
        });
    }

    // Phase 22 (D-04): per-vault auto-refresh scheduler — spawned
    // UNCONDITIONALLY (runtime-created vaults via /vaults/create are DB-driven
    // and never appear in the config-built github_sources list). Sleep-first
    // house style: the first tick lands 60s after boot; ticks are sequential,
    // so a slow tick delays the next rather than piling up.
    {
        let sched_store = store.clone();
        let sched_data_dir = data_dir.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(60)).await;
                morinet::server::auto_refresh_tick(&sched_store, &sched_data_dir).await;
            }
        });
    }

    let app = morinet::server::build_router(rt, store);
    let listener = tokio::net::TcpListener::bind(&bind_addr).await?;
    println!("morinet {} listening on http://{bind_addr}", version());
    axum::serve(listener, app).await?;
    Ok(())
}
