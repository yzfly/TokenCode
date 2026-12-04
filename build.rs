//! Embeds every file of the web page (web/*.html, .js, .css, .svg), as FreeHand's server serves its web/ folder.
use std::fmt::Write;

fn main() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("web");
    println!("cargo:rerun-if-changed=web");
    let mut names: Vec<String> = std::fs::read_dir(&dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    let mut out = String::from("pub static FILES: &[(&str, &[u8], &str)] = &[\n");
    for name in names {
        let kind = match name.rsplit_once('.').map(|(_, e)| e) {
            Some("html") => "text/html; charset=utf-8",
            Some("js") => "text/javascript; charset=utf-8",
            Some("css") => "text/css; charset=utf-8",
            Some("svg") => "image/svg+xml",
            _ => continue,
        };
        let path = if name == "index.html" { "/".to_string() } else { format!("/{name}") };
        let _ = writeln!(out, "    ({path:?}, include_bytes!({:?}), {kind:?}),", dir.join(&name).display().to_string());
    }
    out.push_str("];\n");
    std::fs::write(std::path::Path::new(&std::env::var("OUT_DIR").unwrap()).join("static_files.rs"), out).unwrap();
}
