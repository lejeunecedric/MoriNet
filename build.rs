// `sqlx::migrate!("./migrations")` (src/store.rs) embeds each migration file via
// `include_str!`, so cargo only watches migration files that already exist:
// adding a new migration file would not recompile the crate and the macro would
// never re-run. Watch the whole directory recursively so any add/modify/remove
// of a migration reliably dirties the package and triggers recompilation.
fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=migrations/");
}
