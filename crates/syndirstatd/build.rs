use std::env;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

fn collect_files(root: &Path, dir: &Path, out: &mut Vec<(String, PathBuf)>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();

    for path in paths {
        if path.is_dir() {
            collect_files(root, &path, out);
        } else if path.is_file()
            && let Ok(rel) = path.strip_prefix(root)
        {
            let key = rel.to_string_lossy().replace('\\', "/");
            out.push((key, path));
        }
    }
}

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let web_dist = manifest_dir.join("../../web/dist");
    let frontend_dist = manifest_dir.join("../../frontend/dist");

    println!("cargo:rerun-if-changed={}", web_dist.display());
    println!("cargo:rerun-if-changed={}", frontend_dist.display());

    let selected_dist = if web_dist.join("index.html").is_file() {
        Some(web_dist)
    } else if frontend_dist.join("index.html").is_file() {
        Some(frontend_dist)
    } else {
        None
    };

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let dest_file = out_dir.join("embedded_assets.rs");
    let mut f = fs::File::create(&dest_file).expect("create embedded_assets.rs");

    if let Some(dist_root) = selected_dist {
        let canonical_root = dist_root.canonicalize().unwrap_or(dist_root);
        let mut files = Vec::new();
        collect_files(&canonical_root, &canonical_root, &mut files);

        writeln!(f, "pub static EMBEDDED_ASSETS: &[(&str, &[u8])] = &[").unwrap();
        for (rel, abs) in &files {
            println!("cargo:rerun-if-changed={}", abs.display());
            writeln!(
                f,
                "    ({:?}, include_bytes!({:?})),",
                rel,
                abs.to_string_lossy()
            )
            .unwrap();
        }
        writeln!(f, "];").unwrap();
    } else {
        writeln!(f, "pub static EMBEDDED_ASSETS: &[(&str, &[u8])] = &[];").unwrap();
    }
}
