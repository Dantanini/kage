use std::path::Path;

fn triple(v: &str) -> Option<(u64, u64, u64)> {
    let mut it = v.split('.');
    let a = it.next()?.parse().ok()?;
    let b = it.next()?.parse().ok()?;
    let c = it.next()?.parse().ok()?;
    if it.next().is_some() {
        return None;
    }
    Some((a, b, c))
}

/// `v0.0.171-some-slug.md` → (0, 0, 171)；其他檔名 → None。
fn fragment_version(name: &str) -> Option<(u64, u64, u64)> {
    let rest = name.strip_prefix('v')?.strip_suffix(".md")?;
    let (ver, slug) = rest.split_once('-')?;
    let ok_slug = !slug.is_empty()
        && !slug.starts_with('-')
        && slug
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
    if !ok_slug {
        return None;
    }
    triple(ver)
}

fn main() {
    let root = std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR");
    let root = Path::new(&root);
    println!("cargo:rerun-if-changed=CHANGELOG.md");
    println!("cargo:rerun-if-changed=changelog.d");

    let mut versions: Vec<(u64, u64, u64)> = Vec::new();
    if let Ok(text) = std::fs::read_to_string(root.join("CHANGELOG.md")) {
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("## v") {
                if let Some(v) = rest.split_whitespace().next().and_then(triple) {
                    versions.push(v);
                }
            }
        }
    }
    if let Ok(rd) = std::fs::read_dir(root.join("changelog.d")) {
        for e in rd.flatten() {
            if let Some(v) = fragment_version(&e.file_name().to_string_lossy()) {
                versions.push(v);
            }
        }
    }
    let version = match versions.into_iter().max() {
        Some((a, b, c)) => format!("{a}.{b}.{c}"),
        // 沒有任何條目（不該發生）：退回 Cargo.toml，至少編得過、看得出來。
        None => std::env::var("CARGO_PKG_VERSION").unwrap_or_default(),
    };
    // Keep numeric update ordering independent of the distribution's preview suffix.
    let preview = std::env::var("CARGO_PKG_VERSION_PRE").unwrap_or_default();
    let label = if preview.is_empty() {
        version.clone()
    } else {
        let label = format!("{version}-{preview}");
        assert_eq!(
            label,
            std::env::var("CARGO_PKG_VERSION").unwrap(),
            "preview package and changelog version disagree"
        );
        label
    };
    println!("cargo:rustc-env=KAGE_BUILD_LABEL={label}");
    println!("cargo:rustc-env=KAGE_VERSION={version}");
    println!("cargo:rustc-env=KAGE_VERSION_ROOT={}", root.display());
}
