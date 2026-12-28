pub fn parse_archive<'a>(metadata: &'a str, base: &str) -> Option<(&'a str, bool)> {
    let (commit, refs) = metadata.split_once('\n')?;
    let commit = commit.trim_end_matches('\r');
    if !matches!(commit.len(), 40 | 64) || !commit.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let tag = format!("tag: v{base}");
    let release = refs.trim_end().split(", ").any(|name| name == tag);
    Some((commit, release))
}

pub fn format_version(base: &str, commit: Option<&str>, release: bool, dirty: bool) -> String {
    let mut version = match (commit, release && !dirty) {
        (Some(commit), false) => format!("{base}+{}", &commit[..7]),
        _ => base.to_owned(),
    };
    if dirty && commit.is_some() {
        version.push_str(".dirty");
    }
    version
}

#[cfg(test)]
mod tests {
    use super::{format_version, parse_archive};

    #[test]
    fn reads_exported_commit_and_exact_tag() {
        let commit = "1234567890abcdef1234567890abcdef12345678";
        let development = format!("{commit}\nHEAD -> main, tag: v0.1.0-rc1\n");
        let release = format!("{commit}\ntag: v0.1.0, main\n");
        assert_eq!(parse_archive(&development, "0.1.0"), Some((commit, false)));
        assert_eq!(parse_archive(&release, "0.1.0"), Some((commit, true)));
        assert_eq!(parse_archive("$Format:%H$\n$Format:%D$\n", "0.1.0"), None);
        assert_eq!(parse_archive("1234567\n\n", "0.1.0"), None);
    }

    #[test]
    fn formats_build_provenance() {
        assert_eq!(
            format_version("0.1.0", Some("123456789"), false, false),
            "0.1.0+1234567"
        );
        assert_eq!(
            format_version("0.1.0", Some("123456789"), false, true),
            "0.1.0+1234567.dirty"
        );
        assert_eq!(
            format_version("0.1.0", Some("123456789"), true, false),
            "0.1.0"
        );
        assert_eq!(
            format_version("0.1.0", Some("123456789"), true, true),
            "0.1.0+1234567.dirty"
        );
        assert_eq!(format_version("0.1.0", None, false, false), "0.1.0");
    }
}
