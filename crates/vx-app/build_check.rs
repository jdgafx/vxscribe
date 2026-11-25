// Shared by build.rs (`include!`) and the vx-app tests: what a build must refuse.

/// A release build without the built-in Google sign-in app would ship a Connect Google that
/// cannot work for anyone, so it stops here, naming what is missing. `VXSCRIBE_ALLOW_NO_GOOGLE=1`
/// builds one on purpose (people then add a sign-in app in Settings).
pub fn release_refusal(profile: &str, get: impl Fn(&str) -> Option<String>) -> Option<String> {
    let missing: Vec<&str> = ["VXSCRIBE_GOOGLE_CLIENT_ID", "VXSCRIBE_GOOGLE_CLIENT_SECRET"]
        .into_iter()
        .filter(|name| get(name).is_none_or(|v| v.trim().is_empty()))
        .collect();
    if profile != "release"
        || missing.is_empty()
        || get("VXSCRIBE_ALLOW_NO_GOOGLE").as_deref() == Some("1")
    {
        return None;
    }
    Some(format!(
        "release build refused: {} not set, so Connect Google would not work in this build. \
         Set VXSCRIBE_GOOGLE_CLIENT_ID and VXSCRIBE_GOOGLE_CLIENT_SECRET (the Desktop-app client, \
         see ARCHITECTURE.md › Built-in Sign-in Apps), or set VXSCRIBE_ALLOW_NO_GOOGLE=1 to build \
         one without Google sign-in on purpose.",
        missing.join(" and ")
    ))
}
