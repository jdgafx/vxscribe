// The built-in Google sign-in app comes from the build environment, never from git
// (`accounts::BuiltinClients::COMPILED` reads it with `option_env!`). See ARCHITECTURE.md.
include!("build_check.rs");

fn main() {
    let get = |name: &str| std::env::var(name).ok();
    for name in [
        "VXSCRIBE_GOOGLE_CLIENT_ID",
        "VXSCRIBE_GOOGLE_CLIENT_SECRET",
        "VXSCRIBE_ALLOW_NO_GOOGLE",
    ] {
        println!("cargo:rerun-if-env-changed={name}");
    }
    for name in ["VXSCRIBE_GOOGLE_CLIENT_ID", "VXSCRIBE_GOOGLE_CLIENT_SECRET"] {
        if get(name).is_none_or(|v| v.trim().is_empty()) {
            println!(
                "cargo:warning={name} is not set: this build has no built-in Google sign-in \
                 (people must add a sign-in app in Settings). See ARCHITECTURE.md."
            );
        }
    }
    if let Some(why) = release_refusal(&std::env::var("PROFILE").unwrap_or_default(), get) {
        panic!("{why}");
    }
}
