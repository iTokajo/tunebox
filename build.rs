//! Embeds the Google OAuth client at build time so users only see
//! "Sign in with Google". Source, in order: env vars YTM_CLIENT_ID /
//! YTM_CLIENT_SECRET, or the gitignored file `oauth_client.json`
//! (`{"client_id": "...", "client_secret": "..."}`, or the JSON Google
//! Cloud lets you download for the client).
fn main() {
    println!("cargo:rerun-if-env-changed=YTM_CLIENT_ID");
    println!("cargo:rerun-if-env-changed=YTM_CLIENT_SECRET");
    println!("cargo:rerun-if-changed=oauth_client.json");

    let mut id = std::env::var("YTM_CLIENT_ID").unwrap_or_default();
    let mut secret = std::env::var("YTM_CLIENT_SECRET").unwrap_or_default();
    if (id.is_empty() || secret.is_empty())
        && let Ok(text) = std::fs::read_to_string("oauth_client.json")
    {
        id = json_field(&text, "client_id").unwrap_or_default();
        secret = json_field(&text, "client_secret").unwrap_or_default();
    }
    if id.is_empty() || secret.is_empty() {
        println!("cargo:warning=No OAuth client embedded (set YTM_CLIENT_ID/YTM_CLIENT_SECRET or add oauth_client.json); the app will ask for one.");
    }
    println!("cargo:rustc-env=YTM_EMBEDDED_CLIENT_ID={id}");
    println!("cargo:rustc-env=YTM_EMBEDDED_CLIENT_SECRET={secret}");

    // Windows: embed the app icon and version info into the .exe.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/icon/icon.ico");
        res.set("ProductName", "YTMusic Standalone");
        res.set("FileDescription", "YTMusic Standalone");
        if let Err(e) = res.compile() {
            println!("cargo:warning=could not embed Windows icon: {e}");
        }
    }

    let config = slint_build::CompilerConfiguration::new().with_style("fluent-dark".into());
    slint_build::compile_with_config("ui/app.slint", config).expect("Slint build failed");
}

/// Tiny extractor for `"key": "value"` so the build script needs no JSON crate.
/// Works for both the flat format and Google's {"installed": {...}} download.
fn json_field(text: &str, key: &str) -> Option<String> {
    let k = format!("\"{key}\"");
    let rest = &text[text.find(&k)? + k.len()..];
    let rest = &rest[rest.find(':')? + 1..];
    let start = rest.find('"')? + 1;
    let end = start + rest[start..].find('"')?;
    Some(rest[start..end].to_string())
}
