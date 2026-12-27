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
    use super::format_version;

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
