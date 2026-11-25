// The built-in Google sign-in app comes from the build environment, never from git
// (`accounts::BuiltinClients::COMPILED` reads it with `option_env!`).
fn main() {
    for name in ["VXSCRIBE_GOOGLE_CLIENT_ID", "VXSCRIBE_GOOGLE_CLIENT_SECRET"] {
        println!("cargo:rerun-if-env-changed={name}");
        if std::env::var(name).map_or(true, |v| v.trim().is_empty()) {
            println!(
                "cargo:warning={name} is not set: this build has no built-in Google sign-in \
                 (people must add a sign-in app in Settings). See ARCHITECTURE.md."
            );
        }
    }
}
