//! `sqlx::migrate!` embeds the migrations at compile time but notices only edits to files it has already seen: a
//! new migration would be left out of the next build. Rebuild whenever the directory changes.

#[expect(clippy::disallowed_macros, reason = "cargo reads a build script's instructions from its stdout")]
fn main() {
    println!("cargo:rerun-if-changed=../../../migrations");
}
