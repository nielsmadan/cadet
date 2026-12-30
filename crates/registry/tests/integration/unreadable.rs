use cadet_registry::Registry;

#[test]
fn only_a_registry_that_is_absent_counts_as_empty() {
    let home = tempfile::tempdir().unwrap();
    let mut registry = Registry::load_from(home.path().join("new")).unwrap();
    assert!(registry.projects.is_empty());
    registry.update(|_| Ok(())).unwrap();
    assert!(home.path().join("new/config.toml").exists());
}

#[test]
fn an_unreadable_registry_is_reported_and_left_as_it_is() {
    let home = tempfile::tempdir().unwrap();
    let file = home.path().join("config.toml");
    let mut registry = Registry::load_from(home.path().to_path_buf()).unwrap();
    let bytes = b"[projects.work]\npath = \"/caf\xe9\"\n";
    std::fs::write(&file, bytes).unwrap();
    assert!(Registry::load_from(home.path().to_path_buf()).is_err());
    assert!(registry.update(|_| Ok(())).is_err());
    assert_eq!(std::fs::read(&file).unwrap(), bytes);
}

#[cfg(unix)]
#[test]
fn a_registry_link_whose_target_is_missing_is_not_replaced() {
    let home = tempfile::tempdir().unwrap();
    let file = home.path().join("config.toml");
    let mut registry = Registry::load_from(home.path().to_path_buf()).unwrap();
    std::os::unix::fs::symlink(home.path().join("unmounted/config.toml"), &file).unwrap();
    assert!(registry.update(|_| Ok(())).is_err());
    assert!(file.symlink_metadata().unwrap().is_symlink());
}
