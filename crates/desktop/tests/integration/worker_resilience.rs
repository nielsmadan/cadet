use cadet_backend_local_db::{LocalDbBackend, Place};
use cadet_desktop::DesktopConfig;
use cadet_desktop::service::{CadetService, CadetWorker, CreateDraft};
use cadet_desktop::window::{CadetWindow, MARKDOWN_FALLBACK_INTERVAL};
use cadet_registry::{BackendKind, Project, Registry};
use gpui::{AnyWindowHandle, AppContext as _, Entity, TestAppContext, VisualTestContext};
use gpui_component::Root;
use std::path::Path;
use std::time::{Duration, Instant};

fn today() -> jiff::civil::Date {
    jiff::civil::date(2026, 8, 10)
}

fn add_project(home: &Path, id: &str, prefix: &str, backend: BackendKind, path: &Path) {
    let config_path = match backend {
        BackendKind::Markdown => {
            std::fs::create_dir_all(path).unwrap();
            path.join("project.toml")
        }
        _ => {
            let config = path.with_extension("toml");
            LocalDbBackend::initialize(&Place::new(path.to_path_buf(), config.clone())).unwrap();
            config
        }
    };
    std::fs::write(
        config_path,
        format!(
            "[project]\nid = \"{id}\"\nname = \"Project {id}\"\nprefix = \"{prefix}\"\n\n\
             [tasks]\nmatch = \"frontmatter\"\n\n\
             [workflow]\nstates = [\"todo\", \"doing\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n"
        ),
    )
    .unwrap();
    let mut reg = Registry::load_from(home.to_path_buf()).unwrap();
    reg.upsert_project(Project {
        id: id.into(),
        path: Some(path.to_path_buf()),
        place: None,
        backend,
        url: None,
        remote_project: None,
        token_env: None,
        source: None,
        dirs: vec![],
    });
    reg.save().unwrap();
}

fn open_window(
    config: DesktopConfig,
    worker: Option<CadetWorker>,
    cx: &mut TestAppContext,
) -> (Entity<CadetWindow>, AnyWindowHandle, VisualTestContext) {
    cx.executor().allow_parking();
    cx.update(gpui_component::init);
    let mut slot = None;
    let window = cx.add_window(|window, cx| {
        let view = cx.new(|cx| {
            let mut win = CadetWindow::new_with_worker(config, worker, window, cx);
            win.set_today_override(Some(today()));
            win
        });
        slot = Some(view.clone());
        Root::new(view, window, cx)
    });
    let handle: AnyWindowHandle = window.into();
    let vcx = VisualTestContext::from_window(handle, cx);
    (slot.unwrap(), handle, vcx)
}

fn open_window_with_silent_watcher(
    config: DesktopConfig,
    worker: Option<CadetWorker>,
    cx: &mut TestAppContext,
) -> (Entity<CadetWindow>, AnyWindowHandle, VisualTestContext) {
    cx.executor().allow_parking();
    cx.update(gpui_component::init);
    let mut slot = None;
    let window = cx.add_window(|window, cx| {
        let view = cx.new(|cx| {
            let mut win = CadetWindow::new_with_silent_watcher(config, worker, window, cx);
            win.set_today_override(Some(today()));
            win
        });
        slot = Some(view.clone());
        Root::new(view, window, cx)
    });
    let handle: AnyWindowHandle = window.into();
    let vcx = VisualTestContext::from_window(handle, cx);
    (slot.unwrap(), handle, vcx)
}

fn wait_until(
    vcx: &mut VisualTestContext,
    limit: Duration,
    what: &str,
    pred: impl Fn(&mut VisualTestContext) -> bool,
) {
    let start = Instant::now();
    loop {
        vcx.run_until_parked();
        if pred(vcx) {
            return;
        }
        assert!(start.elapsed() < limit, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn wait_until_with_clock(
    vcx: &mut VisualTestContext,
    limit: Duration,
    tick: Duration,
    what: &str,
    pred: impl Fn(&mut VisualTestContext) -> bool,
) {
    let start = Instant::now();
    loop {
        vcx.executor().advance_clock(tick);
        vcx.run_until_parked();
        if pred(vcx) {
            return;
        }
        assert!(start.elapsed() < limit, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[gpui::test]
fn locked_local_project_does_not_hold_up_other_project_and_retries_after_unlock(
    cx: &mut TestAppContext,
) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let home = root.join("home");
    add_project(&home, "aa", "AA", BackendKind::Markdown, &root.join("aa"));
    add_project(&home, "bb", "BB", BackendKind::Markdown, &root.join("bb"));

    let svc = CadetService::new(home.clone());
    svc.create_task(
        "aa",
        CreateDraft {
            title: "Task inside AA".into(),
            ..Default::default()
        },
        today(),
    )
    .unwrap();

    let reg = Registry::load_from(home.clone()).unwrap();
    let lock_aa = reg.lock_tasks(reg.find("aa").unwrap(), |_| {}).unwrap();

    let config = DesktopConfig {
        cadet_home: home.clone(),
        enable_global_hotkeys: false,
        enable_watcher: false,
        watcher_poll_interval: None,
    };
    let worker = CadetWorker::with_lock_wait_limit(home.clone(), Duration::from_millis(250));
    let (view, _handle, mut vcx) = open_window(config, Some(worker), cx);
    vcx.update(|_, cx| {
        view.update(cx, |w, _| w.set_lock_retry_base(Duration::from_millis(120)));
    });

    wait_until(
        &mut vcx,
        Duration::from_secs(5),
        "workspace loaded",
        |vcx| view.read_with(vcx, |w, _| w.model().workspace_loaded),
    );
    assert!(view.read_with(&vcx, |w, _| {
        let aa = w.model().project_snapshot("aa").unwrap();
        let bb = w.model().project_snapshot("bb").unwrap();
        aa.lock_busy && aa.error.is_some() && !bb.lock_busy && bb.error.is_none()
    }));

    vcx.update(|_, cx| {
        view.update(cx, |w, cx| {
            w.request_create_task(
                "bb".into(),
                CreateDraft {
                    title: "Immediate in BB".into(),
                    ..Default::default()
                },
                cx,
            );
        });
    });
    wait_until(&mut vcx, Duration::from_secs(3), "BB task created", |vcx| {
        view.read_with(vcx, |w, _| {
            w.model()
                .project_snapshot("bb")
                .is_some_and(|p| p.tasks.iter().any(|r| r.summary.title == "Immediate in BB"))
        })
    });
    assert!(view.read_with(&vcx, |w, _| {
        w.model()
            .project_snapshot("aa")
            .is_some_and(|p| p.lock_busy)
    }));

    drop(lock_aa);
    let start = Instant::now();
    loop {
        vcx.executor().advance_clock(Duration::from_millis(200));
        vcx.run_until_parked();
        let recovered = view.read_with(&vcx, |w, _| {
            w.model().project_snapshot("aa").is_some_and(|p| {
                !p.lock_busy
                    && p.error.is_none()
                    && p.tasks.iter().any(|r| r.summary.title == "Task inside AA")
            })
        });
        if recovered {
            break;
        }
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "aa did not recover after unlock"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[gpui::test]
fn local_db_project_auto_refreshes_on_external_write_without_self_write_loop(
    cx: &mut TestAppContext,
) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let home = root.join("home");
    let db_path = root.join("scratch.db");
    add_project(&home, "db", "DB", BackendKind::LocalDb, &db_path);

    let config = DesktopConfig {
        cadet_home: home.clone(),
        enable_global_hotkeys: false,
        enable_watcher: true,
        watcher_poll_interval: Some(Duration::from_millis(40)),
    };
    let (view, _handle, mut vcx) = open_window(config, None, cx);
    wait_until(&mut vcx, Duration::from_secs(5), "initial load", |vcx| {
        view.read_with(vcx, |w, _| {
            w.model().workspace_loaded && w.model().project_snapshot("db").is_some()
        })
    });
    assert_eq!(
        view.read_with(&vcx, |w, _| {
            w.model().project_snapshot("db").unwrap().tasks.len()
        }),
        0
    );

    let external = CadetService::new(home.clone());
    external
        .create_task(
            "db",
            CreateDraft {
                title: "Added by CLI".into(),
                ..Default::default()
            },
            today(),
        )
        .unwrap();

    wait_until_with_clock(
        &mut vcx,
        Duration::from_secs(5),
        Duration::from_millis(50),
        "external local-db task to appear",
        |vcx| {
            view.read_with(vcx, |w, _| {
                w.model()
                    .project_snapshot("db")
                    .is_some_and(|p| p.tasks.iter().any(|r| r.summary.title == "Added by CLI"))
            })
        },
    );

    vcx.update(|_, cx| {
        view.update(cx, |w, cx| {
            w.request_create_task(
                "db".into(),
                CreateDraft {
                    title: "Added by App".into(),
                    ..Default::default()
                },
                cx,
            );
        });
    });
    wait_until(
        &mut vcx,
        Duration::from_secs(5),
        "app local-db task to appear",
        |vcx| {
            view.read_with(vcx, |w, _| {
                w.active_requests() == 0
                    && w.model()
                        .project_snapshot("db")
                        .is_some_and(|p| p.tasks.iter().any(|r| r.summary.title == "Added by App"))
            })
        },
    );

    let gen_after_own_write = view.read_with(&vcx, |w, _| {
        w.model().project_gens.get("db").copied().unwrap_or(0)
    });
    for _ in 0..10 {
        vcx.executor().advance_clock(Duration::from_millis(50));
        vcx.run_until_parked();
        std::thread::sleep(Duration::from_millis(10));
    }
    let gen_later = view.read_with(&vcx, |w, _| {
        w.model().project_gens.get("db").copied().unwrap_or(0)
    });
    assert_eq!(
        gen_later, gen_after_own_write,
        "own write caused extra refreshes (from gen {gen_after_own_write} to {gen_later})"
    );
}

#[gpui::test]
fn quitting_window_with_changes_waiting_in_two_projects_loses_none(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let home = root.join("home");
    add_project(&home, "aa", "AA", BackendKind::Markdown, &root.join("aa"));
    add_project(&home, "bb", "BB", BackendKind::Markdown, &root.join("bb"));

    let config = DesktopConfig {
        cadet_home: home.clone(),
        enable_global_hotkeys: false,
        enable_watcher: false,
        watcher_poll_interval: None,
    };
    let (view, _handle, mut vcx) = open_window(config, None, cx);
    wait_until(
        &mut vcx,
        Duration::from_secs(5),
        "workspace loaded",
        |vcx| view.read_with(vcx, |w, _| w.model().workspace_loaded),
    );

    let reg = Registry::load_from(home.clone()).unwrap();
    let lock_aa = reg.lock_tasks(reg.find("aa").unwrap(), |_| {}).unwrap();
    let lock_bb = reg.lock_tasks(reg.find("bb").unwrap(), |_| {}).unwrap();

    vcx.update(|_, cx| {
        view.update(cx, |w, cx| {
            w.request_create_task(
                "aa".into(),
                CreateDraft {
                    title: "Quit AA".into(),
                    ..Default::default()
                },
                cx,
            );
            w.request_create_task(
                "bb".into(),
                CreateDraft {
                    title: "Quit BB".into(),
                    ..Default::default()
                },
                cx,
            );
        });
    });

    assert_eq!(view.read_with(&vcx, |w, _| w.active_requests()), 2);
    let locks_released = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let released_flag = std::sync::Arc::clone(&locks_released);
    let releaser = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(250));
        drop(lock_aa);
        drop(lock_bb);
        released_flag.store(true, std::sync::atomic::Ordering::SeqCst);
    });

    cx.quit();
    assert!(
        locks_released.load(std::sync::atomic::Ordering::SeqCst),
        "app quit must wait until locked writes complete"
    );
    releaser.join().unwrap();

    let svc = CadetService::new(home);
    let aa_tasks = svc.load_project("aa", today()).unwrap().tasks;
    let bb_tasks = svc.load_project("bb", today()).unwrap().tasks;
    assert_eq!(aa_tasks.len(), 1);
    assert_eq!(aa_tasks[0].summary.title, "Quit AA");
    assert_eq!(bb_tasks.len(), 1);
    assert_eq!(bb_tasks[0].summary.title, "Quit BB");
}

#[gpui::test]
fn local_db_stamp_check_detects_wal_checkpoint_replace_config_and_folder_removal(
    cx: &mut TestAppContext,
) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let home = root.join("home");
    let proj_dir = root.join("proj");
    std::fs::create_dir_all(&proj_dir).unwrap();
    let db_path = proj_dir.join("work.db");
    let cfg_path = db_path.with_extension("toml");
    add_project(&home, "work", "WRK", BackendKind::LocalDb, &db_path);

    let config = DesktopConfig {
        cadet_home: home.clone(),
        enable_global_hotkeys: false,
        enable_watcher: true,
        watcher_poll_interval: Some(Duration::from_millis(30)),
    };
    let (view, _handle, mut vcx) = open_window(config, None, cx);
    wait_until(&mut vcx, Duration::from_secs(5), "initial load", |vcx| {
        view.read_with(vcx, |w, _| {
            w.model().workspace_loaded && w.model().project_snapshot("work").is_some()
        })
    });

    // 1. WAL-only external write (connection kept open with autocheckpoint disabled).
    let gen0 = view.read_with(&vcx, |w, _| {
        w.model()
            .applied_project_gens
            .get("work")
            .copied()
            .unwrap_or(0)
    });
    let writer = rusqlite::Connection::open(&db_path).unwrap();
    writer
        .execute_batch(
            "PRAGMA wal_autocheckpoint = 0;
             INSERT INTO meta (k, v) VALUES ('probe', 'wal-only');",
        )
        .unwrap();
    wait_until_with_clock(
        &mut vcx,
        Duration::from_secs(5),
        Duration::from_millis(40),
        "WAL-only refresh",
        |vcx| {
            view.read_with(vcx, |w, _| {
                w.model()
                    .applied_project_gens
                    .get("work")
                    .copied()
                    .unwrap_or(0)
                    > gen0
            })
        },
    );

    // 2. Checkpoint + close triggers refresh.
    let gen1 = view.read_with(&vcx, |w, _| {
        w.model()
            .applied_project_gens
            .get("work")
            .copied()
            .unwrap_or(0)
    });
    writer
        .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
        .unwrap();
    drop(writer);
    wait_until_with_clock(
        &mut vcx,
        Duration::from_secs(5),
        Duration::from_millis(40),
        "checkpoint refresh",
        |vcx| {
            view.read_with(vcx, |w, _| {
                w.model()
                    .applied_project_gens
                    .get("work")
                    .copied()
                    .unwrap_or(0)
                    > gen1
            })
        },
    );

    // 3. Replaced database file (prepared separately, then atomically renamed into place).
    let alt_dir = root.join("alt");
    std::fs::create_dir_all(&alt_dir).unwrap();
    let alt_home = root.join("alt_home");
    let alt_db = alt_dir.join("work.db");
    add_project(&alt_home, "work", "WRK", BackendKind::LocalDb, &alt_db);
    CadetService::new(alt_home)
        .create_task(
            "work",
            CreateDraft {
                title: "From replaced DB".into(),
                ..Default::default()
            },
            today(),
        )
        .unwrap();
    std::fs::rename(&alt_db, &db_path).unwrap();
    wait_until_with_clock(
        &mut vcx,
        Duration::from_secs(5),
        Duration::from_millis(40),
        "replaced DB task to appear",
        |vcx| {
            view.read_with(vcx, |w, _| {
                w.model().project_snapshot("work").is_some_and(|p| {
                    p.tasks
                        .iter()
                        .any(|r| r.summary.title == "From replaced DB")
                })
            })
        },
    );

    // 4. Changed .toml config (rename project).
    let cfg_text = std::fs::read_to_string(&cfg_path).unwrap();
    std::fs::write(
        &cfg_path,
        cfg_text.replace("name = \"Project work\"", "name = \"Renamed DB\""),
    )
    .unwrap();
    wait_until_with_clock(
        &mut vcx,
        Duration::from_secs(5),
        Duration::from_millis(40),
        "config rename to appear",
        |vcx| {
            view.read_with(vcx, |w, _| {
                w.model()
                    .project_snapshot("work")
                    .and_then(|p| p.config.as_ref())
                    .is_some_and(|c| c.name == "Renamed DB")
            })
        },
    );

    // 5. Folder removed (moves to error and stays quiet) and put back (recovers).
    let stash = root.join("proj_stash");
    std::fs::rename(&proj_dir, &stash).unwrap();
    wait_until_with_clock(
        &mut vcx,
        Duration::from_secs(5),
        Duration::from_millis(40),
        "missing folder error",
        |vcx| {
            view.read_with(vcx, |w, _| {
                w.active_requests() == 0
                    && w.model()
                        .project_snapshot("work")
                        .is_some_and(|p| p.error.is_some())
            })
        },
    );
    let gen_missing = view.read_with(&vcx, |w, _| {
        w.model().project_gens.get("work").copied().unwrap_or(0)
    });
    for _ in 0..8 {
        vcx.executor().advance_clock(Duration::from_millis(40));
        vcx.run_until_parked();
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        view.read_with(&vcx, |w, _| {
            w.model().project_gens.get("work").copied().unwrap_or(0)
        }),
        gen_missing,
        "missing local-db folder must not trigger endless refreshes"
    );

    std::fs::rename(&stash, &proj_dir).unwrap();
    wait_until_with_clock(
        &mut vcx,
        Duration::from_secs(5),
        Duration::from_millis(40),
        "restored folder recovery",
        |vcx| {
            view.read_with(vcx, |w, _| {
                w.model().project_snapshot("work").is_some_and(|p| {
                    p.error.is_none()
                        && p.tasks
                            .iter()
                            .any(|r| r.summary.title == "From replaced DB")
                })
            })
        },
    );
}

#[gpui::test]
fn local_db_failing_refused_and_locked_projects_do_not_loop_refreshes(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let home = root.join("home");
    let refused_db = root.join("refused.db");
    let live_db = root.join("live.db");
    let live_cfg = live_db.with_extension("toml");
    let startup_locked_db = root.join("locked.db");
    add_project(&home, "refused", "REF", BackendKind::LocalDb, &refused_db);
    add_project(&home, "live", "LIV", BackendKind::LocalDb, &live_db);
    add_project(
        &home,
        "locked",
        "LCK",
        BackendKind::LocalDb,
        &startup_locked_db,
    );

    // Corrupt refused.db BEFORE initial load so it is refused at first load.
    std::fs::write(&refused_db, b"corrupt database header").unwrap();
    let reg_startup = Registry::load_from(home.clone()).unwrap();
    let lock_startup = reg_startup
        .lock_tasks(reg_startup.find("locked").unwrap(), |_| {})
        .unwrap();

    let config = DesktopConfig {
        cadet_home: home.clone(),
        enable_global_hotkeys: false,
        enable_watcher: true,
        watcher_poll_interval: Some(Duration::from_millis(30)),
    };
    let worker = CadetWorker::with_lock_wait_limit(home.clone(), Duration::from_millis(150));
    let (view, _handle, mut vcx) = open_window(config, Some(worker), cx);
    vcx.update(|_, cx| {
        view.update(cx, |w, _| w.set_lock_retry_base(Duration::from_secs(60)));
    });
    wait_until(
        &mut vcx,
        Duration::from_secs(5),
        "workspace loaded",
        |vcx| {
            view.read_with(vcx, |w, _| {
                w.model().workspace_loaded && w.active_requests() == 0
            })
        },
    );
    assert!(view.read_with(&vcx, |w, _| {
        w.model()
            .project_snapshot("refused")
            .is_some_and(|p| p.error.is_some())
            && w.model()
                .project_snapshot("live")
                .is_some_and(|p| p.error.is_none())
            && w.model()
                .project_snapshot("locked")
                .is_some_and(|p| p.lock_busy && p.db_stamp.is_none())
    }));

    // 1. Refused-at-first-load DB and startup-locked DB must stay quiet across ticks.
    let gen_refused_0 = view.read_with(&vcx, |w, _| {
        w.model().project_gens.get("refused").copied().unwrap_or(0)
    });
    let gen_startup_locked_0 = view.read_with(&vcx, |w, _| {
        w.model().project_gens.get("locked").copied().unwrap_or(0)
    });
    for _ in 0..8 {
        vcx.executor().advance_clock(Duration::from_millis(40));
        vcx.run_until_parked();
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        view.read_with(&vcx, |w, _| {
            w.model().project_gens.get("refused").copied().unwrap_or(0)
        }),
        gen_refused_0,
        "refused-at-first-load local-db must not loop refreshes"
    );
    assert_eq!(
        view.read_with(&vcx, |w, _| {
            w.model().project_gens.get("locked").copied().unwrap_or(0)
        }),
        gen_startup_locked_0,
        "startup-locked local-db must record baseline stamp without firing spurious refreshes"
    );
    drop(lock_startup);

    // 2. Introduce a .toml syntax error on live: exactly ONE refresh, then quiet.
    let original_cfg = std::fs::read_to_string(&live_cfg).unwrap();
    let gen_live_0 = view.read_with(&vcx, |w, _| {
        w.model().project_gens.get("live").copied().unwrap_or(0)
    });
    std::fs::write(&live_cfg, "[project\nbroken = true\n").unwrap();
    wait_until_with_clock(
        &mut vcx,
        Duration::from_secs(5),
        Duration::from_millis(40),
        "broken toml error",
        |vcx| {
            view.read_with(vcx, |w, _| {
                w.active_requests() == 0
                    && w.model()
                        .project_snapshot("live")
                        .is_some_and(|p| p.error.is_some())
            })
        },
    );
    let gen_live_broken = view.read_with(&vcx, |w, _| {
        w.model().project_gens.get("live").copied().unwrap_or(0)
    });
    assert_eq!(
        gen_live_broken,
        gen_live_0 + 1,
        "broken .toml should trigger exactly one refresh"
    );
    for _ in 0..8 {
        vcx.executor().advance_clock(Duration::from_millis(40));
        vcx.run_until_parked();
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        view.read_with(&vcx, |w, _| {
            w.model().project_gens.get("live").copied().unwrap_or(0)
        }),
        gen_live_broken,
        "broken .toml must not loop refreshes"
    );

    // Fix .toml -> recovers in one refresh.
    std::fs::write(&live_cfg, &original_cfg).unwrap();
    wait_until_with_clock(
        &mut vcx,
        Duration::from_secs(5),
        Duration::from_millis(40),
        "fixed toml recovery",
        |vcx| {
            view.read_with(vcx, |w, _| {
                w.active_requests() == 0
                    && w.model()
                        .project_snapshot("live")
                        .is_some_and(|p| p.error.is_none())
            })
        },
    );

    // 3. Locked local-db project: stamp check must not loop while lock is held.
    vcx.update(|_, cx| {
        view.update(cx, |w, _| w.set_lock_retry_base(Duration::from_millis(800)));
    });
    let reg = Registry::load_from(home).unwrap();
    let lock_live = reg.lock_tasks(reg.find("live").unwrap(), |_| {}).unwrap();
    // Touch config while locked so stamp changes once -> triggers one refresh that becomes lock_busy.
    std::fs::write(
        &live_cfg,
        original_cfg.replace("name = \"Project live\"", "name = \"Live Locked\""),
    )
    .unwrap();
    wait_until_with_clock(
        &mut vcx,
        Duration::from_secs(5),
        Duration::from_millis(40),
        "locked local-db error",
        |vcx| {
            view.read_with(vcx, |w, _| {
                w.active_requests() == 0
                    && w.model()
                        .project_snapshot("live")
                        .is_some_and(|p| p.lock_busy)
            })
        },
    );
    let gen_locked = view.read_with(&vcx, |w, _| {
        w.model().project_gens.get("live").copied().unwrap_or(0)
    });
    for _ in 0..8 {
        vcx.executor().advance_clock(Duration::from_millis(40));
        vcx.run_until_parked();
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        view.read_with(&vcx, |w, _| {
            w.model().project_gens.get("live").copied().unwrap_or(0)
        }),
        gen_locked,
        "locked local-db must not loop stamp refreshes while files are unchanged"
    );
    drop(lock_live);
    // Once unlocked, lock retry recovers and shows the updated config name without looping.
    wait_until_with_clock(
        &mut vcx,
        Duration::from_secs(5),
        Duration::from_millis(50),
        "unlocked local-db recovery",
        |vcx| {
            view.read_with(vcx, |w, _| {
                w.active_requests() == 0
                    && w.model().project_snapshot("live").is_some_and(|p| {
                        !p.lock_busy
                            && p.error.is_none()
                            && p.config.as_ref().is_some_and(|c| c.name == "Live Locked")
                    })
            })
        },
    );
    let gen_recovered = view.read_with(&vcx, |w, _| {
        w.model().project_gens.get("live").copied().unwrap_or(0)
    });
    for _ in 0..8 {
        vcx.executor().advance_clock(Duration::from_millis(40));
        vcx.run_until_parked();
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        view.read_with(&vcx, |w, _| {
            w.model().project_gens.get("live").copied().unwrap_or(0)
        }),
        gen_recovered,
        "recovered local-db must remain quiet after unlock"
    );
}

#[gpui::test]
fn markdown_dropped_event_recovers_edit_create_delete_rename_same_length_without_focus(
    cx: &mut TestAppContext,
) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let home = root.join("home");
    let md_dir = root.join("md");
    let db_path = root.join("db.sqlite");
    add_project(&home, "md", "MD", BackendKind::Markdown, &md_dir);
    add_project(&home, "db", "DB", BackendKind::LocalDb, &db_path);

    let external = CadetService::new(home.clone());
    let first = external
        .create_task(
            "md",
            CreateDraft {
                title: "Initial alpha".into(),
                ..Default::default()
            },
            today(),
        )
        .unwrap();
    let second = external
        .create_task(
            "md",
            CreateDraft {
                title: "Second task".into(),
                ..Default::default()
            },
            today(),
        )
        .unwrap();
    let first_uid = first.created.uid.clone();
    let second_uid = second.created.uid.clone();

    let config = DesktopConfig {
        cadet_home: home.clone(),
        enable_global_hotkeys: false,
        enable_watcher: true,
        watcher_poll_interval: None,
    };
    let (view, _handle, mut vcx) = open_window_with_silent_watcher(config, None, cx);
    wait_until(&mut vcx, Duration::from_secs(5), "initial load", |vcx| {
        view.read_with(vcx, |w, _| {
            w.model().workspace_loaded
                && w.active_requests() == 0
                && w.model()
                    .project_snapshot("md")
                    .is_some_and(|p| p.tasks.len() == 2)
                && w.model().project_snapshot("db").is_some()
        })
    });
    view.read_with(&vcx, |w, _| w.flush_watcher());

    let find_md_for_uid = |dir: &Path, uid: &str| -> std::path::PathBuf {
        let mut stack = vec![dir.to_path_buf()];
        while let Some(d) = stack.pop() {
            for entry in std::fs::read_dir(&d).unwrap() {
                let p = entry.unwrap().path();
                if p.is_dir() {
                    stack.push(p);
                } else if p.extension().and_then(|e| e.to_str()) == Some("md")
                    && std::fs::read_to_string(&p)
                        .map(|s| s.contains(uid))
                        .unwrap_or(false)
                {
                    return p;
                }
            }
        }
        panic!("task file for {uid} not found");
    };

    let first_path = find_md_for_uid(&md_dir, &first_uid);
    let orig_first = std::fs::read_to_string(&first_path).unwrap();
    std::fs::write(
        &first_path,
        orig_first.replace("Initial alpha", "Recovered alpha"),
    )
    .unwrap();
    wait_until_with_clock(
        &mut vcx,
        Duration::from_secs(5),
        MARKDOWN_FALLBACK_INTERVAL,
        "dropped-event edit to appear without focus",
        |vcx| {
            view.read_with(vcx, |w, _| {
                w.active_requests() == 0
                    && w.model().project_snapshot("md").is_some_and(|p| {
                        p.tasks.iter().any(|t| {
                            t.summary.uid == first_uid && t.summary.title == "Recovered alpha"
                        })
                    })
            })
        },
    );

    #[cfg(unix)]
    {
        let text = std::fs::read_to_string(&first_path).unwrap();
        let same_len = text.replace("Recovered alpha", "SameLen01 alpha");
        assert_eq!(text.len(), same_len.len());
        let preserved_mtime = std::fs::metadata(&first_path).unwrap().modified().unwrap();
        std::thread::sleep(Duration::from_millis(2));
        {
            let file = std::fs::OpenOptions::new()
                .write(true)
                .truncate(true)
                .open(&first_path)
                .unwrap();
            std::io::Write::write_all(&mut &file, same_len.as_bytes()).unwrap();
            file.set_modified(preserved_mtime).unwrap();
        }
        wait_until_with_clock(
            &mut vcx,
            Duration::from_secs(5),
            MARKDOWN_FALLBACK_INTERVAL,
            "same-length preserved-mtime edit to appear",
            |vcx| {
                view.read_with(vcx, |w, _| {
                    w.active_requests() == 0
                        && w.model().project_snapshot("md").is_some_and(|p| {
                            p.tasks.iter().any(|t| {
                                t.summary.uid == first_uid && t.summary.title == "SameLen01 alpha"
                            })
                        })
                })
            },
        );
    }

    external
        .create_task(
            "md",
            CreateDraft {
                title: "Dropped create".into(),
                ..Default::default()
            },
            today(),
        )
        .unwrap();
    wait_until_with_clock(
        &mut vcx,
        Duration::from_secs(5),
        MARKDOWN_FALLBACK_INTERVAL,
        "dropped-event created task to appear",
        |vcx| {
            view.read_with(vcx, |w, _| {
                w.active_requests() == 0
                    && w.model().project_snapshot("md").is_some_and(|p| {
                        p.tasks.iter().any(|t| t.summary.title == "Dropped create")
                    })
            })
        },
    );

    let second_path = find_md_for_uid(&md_dir, &second_uid);
    std::fs::create_dir_all(md_dir.join("nested")).unwrap();
    let renamed_path = md_dir.join("nested/moved-second.md");
    std::fs::rename(&second_path, &renamed_path).unwrap();
    let renamed_text = std::fs::read_to_string(&renamed_path).unwrap();
    std::fs::write(
        &renamed_path,
        renamed_text.replace("Second task", "Renamed second task"),
    )
    .unwrap();
    wait_until_with_clock(
        &mut vcx,
        Duration::from_secs(5),
        MARKDOWN_FALLBACK_INTERVAL,
        "dropped-event rename to refresh",
        |vcx| {
            view.read_with(vcx, |w, _| {
                w.active_requests() == 0
                    && w.model().project_snapshot("md").is_some_and(|p| {
                        p.tasks.iter().any(|t| {
                            t.summary.uid == second_uid && t.summary.title == "Renamed second task"
                        }) && p.known_paths.contains(&renamed_path)
                    })
            })
        },
    );

    let moved_dir_path = md_dir.join("moved_dir/moved-second.md");
    std::fs::rename(md_dir.join("nested"), md_dir.join("moved_dir")).unwrap();
    wait_until_with_clock(
        &mut vcx,
        Duration::from_secs(5),
        MARKDOWN_FALLBACK_INTERVAL,
        "subfolder rename to update known paths",
        |vcx| {
            view.read_with(vcx, |w, _| {
                w.active_requests() == 0
                    && w.model().project_snapshot("md").is_some_and(|p| {
                        p.tasks.iter().any(|t| t.summary.uid == second_uid)
                            && p.known_paths.contains(&moved_dir_path)
                    })
            })
        },
    );

    let gen_before_fs_del = view.read_with(&vcx, |w, _| {
        w.model().project_gens.get("md").copied().unwrap_or(0)
    });
    std::fs::remove_file(&moved_dir_path).unwrap();
    wait_until_with_clock(
        &mut vcx,
        Duration::from_secs(5),
        MARKDOWN_FALLBACK_INTERVAL,
        "dropped-event file deletion to register pending deletion",
        |vcx| {
            view.read_with(vcx, |w, _| {
                w.active_requests() == 0
                    && w.model().project_gens.get("md").copied().unwrap_or(0) > gen_before_fs_del
                    && w.model()
                        .project_snapshot("md")
                        .is_some_and(|p| p.earliest_pending_since_ms.is_some())
            })
        },
    );

    external.delete_task("md", &first_uid, today()).unwrap();
    wait_until_with_clock(
        &mut vcx,
        Duration::from_secs(5),
        MARKDOWN_FALLBACK_INTERVAL,
        "dropped-event CLI deletion to remove task",
        |vcx| {
            view.read_with(vcx, |w, _| {
                w.active_requests() == 0
                    && w.model()
                        .project_snapshot("md")
                        .is_some_and(|p| !p.tasks.iter().any(|t| t.summary.uid == first_uid))
            })
        },
    );

    let gen_before_note = view.read_with(&vcx, |w, _| {
        w.model().project_gens.get("md").copied().unwrap_or(0)
    });
    std::fs::write(md_dir.join("plain-note.md"), "# Just a note\n\nNo state.\n").unwrap();
    for _ in 0..3 {
        vcx.executor().advance_clock(MARKDOWN_FALLBACK_INTERVAL);
        vcx.run_until_parked();
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        view.read_with(&vcx, |w, _| {
            w.model().project_gens.get("md").copied().unwrap_or(0)
        }),
        gen_before_note,
        "plain non-task note edit must not trigger a fallback refresh"
    );

    let selected_before = view.read_with(&vcx, |w, _| {
        w.model().selected_task().map(|t| t.uid.clone())
    });
    vcx.simulate_keystrokes("j");
    vcx.run_until_parked();
    let selected_after = view.read_with(&vcx, |w, _| {
        w.model().selected_task().map(|t| t.uid.clone())
    });
    assert!(selected_before.is_some());
    assert!(selected_after.is_some());
    assert_ne!(selected_before, selected_after);

    external
        .create_task(
            "db",
            CreateDraft {
                title: "Local DB task alongside fallback".into(),
                ..Default::default()
            },
            today(),
        )
        .unwrap();
    wait_until_with_clock(
        &mut vcx,
        Duration::from_secs(5),
        Duration::from_secs(2),
        "local-db polling to remain active alongside markdown fallback",
        |vcx| {
            view.read_with(vcx, |w, _| {
                w.active_requests() == 0
                    && w.model().project_snapshot("db").is_some_and(|p| {
                        p.tasks
                            .iter()
                            .any(|t| t.summary.title == "Local DB task alongside fallback")
                    })
            })
        },
    );
}

#[gpui::test]
fn markdown_fallback_does_not_loop_on_errors_or_locks_and_recovers_silently(
    cx: &mut TestAppContext,
) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let home = root.join("home");
    let md_dir = root.join("md");
    add_project(&home, "md", "MD", BackendKind::Markdown, &md_dir);
    let cfg_path = md_dir.join("project.toml");
    let original_cfg = std::fs::read_to_string(&cfg_path).unwrap();

    std::fs::write(&cfg_path, "[project\nbroken = true\n").unwrap();

    let config = DesktopConfig {
        cadet_home: home.clone(),
        enable_global_hotkeys: false,
        enable_watcher: true,
        watcher_poll_interval: None,
    };
    let worker = CadetWorker::with_lock_wait_limit(home.clone(), Duration::from_millis(80));
    let (view, _handle, mut vcx) = open_window_with_silent_watcher(config, Some(worker), cx);
    vcx.update(|_, cx| {
        view.update(cx, |w, _| w.set_lock_retry_base(Duration::from_millis(80)));
    });
    wait_until(
        &mut vcx,
        Duration::from_secs(5),
        "initial error load",
        |vcx| {
            view.read_with(vcx, |w, _| {
                w.model().workspace_loaded
                    && w.active_requests() == 0
                    && w.model()
                        .project_snapshot("md")
                        .is_some_and(|p| p.error.is_some() && !p.lock_busy)
            })
        },
    );

    let gen_broken = view.read_with(&vcx, |w, _| {
        w.model().project_gens.get("md").copied().unwrap_or(0)
    });
    for _ in 0..5 {
        vcx.executor().advance_clock(MARKDOWN_FALLBACK_INTERVAL);
        vcx.run_until_parked();
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        view.read_with(&vcx, |w, _| {
            w.model().project_gens.get("md").copied().unwrap_or(0)
        }),
        gen_broken,
        "broken markdown project must not loop fallback refreshes"
    );

    std::fs::write(&cfg_path, &original_cfg).unwrap();
    wait_until_with_clock(
        &mut vcx,
        Duration::from_secs(5),
        MARKDOWN_FALLBACK_INTERVAL,
        "fixed markdown project to recover silently",
        |vcx| {
            view.read_with(vcx, |w, _| {
                w.active_requests() == 0
                    && w.model()
                        .project_snapshot("md")
                        .is_some_and(|p| p.error.is_none() && !p.lock_busy)
            })
        },
    );

    let pending_note = md_dir.join("pending-note.md");
    std::fs::write(
        &pending_note,
        "---\nstate: todo\ntitle: \"Pending adoption\"\n---\nBody\n",
    )
    .unwrap();
    wait_until_with_clock(
        &mut vcx,
        Duration::from_secs(5),
        MARKDOWN_FALLBACK_INTERVAL,
        "pending-adoption note to be noticed",
        |vcx| {
            view.read_with(vcx, |w, _| {
                w.active_requests() == 0
                    && w.model()
                        .project_snapshot("md")
                        .is_some_and(|p| p.pending_adoption == 1)
            })
        },
    );
    std::fs::write(&pending_note, "# Demoted to plain note\n").unwrap();
    wait_until_with_clock(
        &mut vcx,
        Duration::from_secs(5),
        MARKDOWN_FALLBACK_INTERVAL,
        "demoted pending-adoption note to clear banner",
        |vcx| {
            view.read_with(vcx, |w, _| {
                w.active_requests() == 0
                    && w.model()
                        .project_snapshot("md")
                        .is_some_and(|p| p.pending_adoption == 0)
            })
        },
    );

    let reg = Registry::load_from(home).unwrap();
    let lock = reg.lock_tasks(reg.find("md").unwrap(), |_| {}).unwrap();
    std::fs::write(
        &cfg_path,
        original_cfg.replace("name = \"Project md\"", "name = \"Unlocked Name\""),
    )
    .unwrap();
    wait_until_with_clock(
        &mut vcx,
        Duration::from_secs(5),
        MARKDOWN_FALLBACK_INTERVAL,
        "locked markdown project to enter lock_busy",
        |vcx| {
            view.read_with(vcx, |w, _| {
                w.active_requests() == 0
                    && w.model()
                        .project_snapshot("md")
                        .is_some_and(|p| p.lock_busy)
            })
        },
    );
    drop(lock);
    wait_until_with_clock(
        &mut vcx,
        Duration::from_secs(5),
        Duration::from_millis(50),
        "unlocked markdown project to recover with updated config",
        |vcx| {
            view.read_with(vcx, |w, _| {
                w.active_requests() == 0
                    && w.model().project_snapshot("md").is_some_and(|p| {
                        !p.lock_busy
                            && p.error.is_none()
                            && p.config.as_ref().is_some_and(|c| c.name == "Unlocked Name")
                    })
            })
        },
    );

    let moved_root = root.join("md-moved");
    std::fs::rename(&md_dir, &moved_root).unwrap();
    wait_until_with_clock(
        &mut vcx,
        Duration::from_secs(5),
        MARKDOWN_FALLBACK_INTERVAL,
        "moved project root to surface error via fallback",
        |vcx| {
            view.read_with(vcx, |w, _| {
                w.active_requests() == 0
                    && w.model()
                        .project_snapshot("md")
                        .is_some_and(|p| p.error.is_some() && !p.lock_busy)
            })
        },
    );
    let gen_missing = view.read_with(&vcx, |w, _| {
        w.model().project_gens.get("md").copied().unwrap_or(0)
    });
    for _ in 0..4 {
        vcx.executor().advance_clock(MARKDOWN_FALLBACK_INTERVAL);
        vcx.run_until_parked();
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        view.read_with(&vcx, |w, _| {
            w.model().project_gens.get("md").copied().unwrap_or(0)
        }),
        gen_missing,
        "missing project root must not loop fallback refreshes"
    );

    std::fs::rename(&moved_root, &md_dir).unwrap();
    wait_until_with_clock(
        &mut vcx,
        Duration::from_secs(5),
        MARKDOWN_FALLBACK_INTERVAL,
        "restored project root to recover via fallback",
        |vcx| {
            view.read_with(vcx, |w, _| {
                w.active_requests() == 0
                    && w.model().project_snapshot("md").is_some_and(|p| {
                        p.error.is_none()
                            && !p.lock_busy
                            && p.config.as_ref().is_some_and(|c| c.name == "Unlocked Name")
                    })
            })
        },
    );

    vcx.update(|_, cx| {
        view.update(cx, |w, _| w.set_lock_retry_base(Duration::from_secs(25)));
    });
    let lock_quiet = reg.lock_tasks(reg.find("md").unwrap(), |_| {}).unwrap();
    std::fs::write(
        &cfg_path,
        original_cfg.replace("name = \"Project md\"", "name = \"Locked Quiet\""),
    )
    .unwrap();
    wait_until_with_clock(
        &mut vcx,
        Duration::from_secs(5),
        MARKDOWN_FALLBACK_INTERVAL,
        "locked markdown project to enter lock_busy for quiet check",
        |vcx| {
            view.read_with(vcx, |w, _| {
                w.active_requests() == 0
                    && w.model()
                        .project_snapshot("md")
                        .is_some_and(|p| p.lock_busy)
            })
        },
    );
    let gen_locked = view.read_with(&vcx, |w, _| {
        w.model().project_gens.get("md").copied().unwrap_or(0)
    });
    vcx.executor().advance_clock(MARKDOWN_FALLBACK_INTERVAL);
    vcx.run_until_parked();
    std::thread::sleep(Duration::from_millis(10));
    assert_eq!(
        view.read_with(&vcx, |w, _| {
            w.model().project_gens.get("md").copied().unwrap_or(0)
        }),
        gen_locked,
        "locked markdown project must not trigger fallback refresh before lock retry"
    );
    drop(lock_quiet);
}

#[gpui::test]
fn markdown_fallback_refresh_preserves_unsaved_detail_edits(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let home = root.join("home");
    let md_dir = root.join("md");
    add_project(&home, "md", "MD", BackendKind::Markdown, &md_dir);

    let external = CadetService::new(home.clone());
    let open_task = external
        .create_task(
            "md",
            CreateDraft {
                title: "Open task".into(),
                body: "Original body".into(),
                ..Default::default()
            },
            today(),
        )
        .unwrap();
    let sibling = external
        .create_task(
            "md",
            CreateDraft {
                title: "Sibling task".into(),
                ..Default::default()
            },
            today(),
        )
        .unwrap();
    let open_uid = open_task.created.uid.clone();
    let sibling_uid = sibling.created.uid.clone();

    let config = DesktopConfig {
        cadet_home: home,
        enable_global_hotkeys: false,
        enable_watcher: true,
        watcher_poll_interval: None,
    };
    let (view, _handle, mut vcx) = open_window_with_silent_watcher(config, None, cx);
    wait_until(&mut vcx, Duration::from_secs(5), "initial load", |vcx| {
        view.read_with(vcx, |w, _| {
            w.model().workspace_loaded
                && w.active_requests() == 0
                && w.model()
                    .project_snapshot("md")
                    .is_some_and(|p| p.tasks.len() == 2)
        })
    });
    view.read_with(&vcx, |w, _| w.flush_watcher());

    vcx.update(|window, cx| {
        view.update(cx, |w, cx| {
            w.push_detail(open_task.created.clone(), window, cx);
        });
    });
    wait_until(&mut vcx, Duration::from_secs(5), "detail load", |vcx| {
        view.read_with(vcx, |w, _| {
            w.active_requests() == 0
                && w.detail_editor()
                    .is_some_and(|e| e.detail.task.uid.as_str() == open_uid)
        })
    });

    vcx.update(|window, cx| {
        view.update(cx, |w, cx| {
            w.set_detail_body_editing(true, window, cx);
            let body = w
                .detail_editor()
                .expect("detail editor")
                .body_textarea
                .clone();
            body.update(cx, |state, cx| state.focus(window, cx));
        });
    });
    vcx.simulate_keystrokes("secondary-a");
    vcx.simulate_input("Unsaved local draft text");
    vcx.run_until_parked();
    assert!(view.read_with(&vcx, |w, _| {
        w.detail_editor().is_some_and(|e| e.body_dirty)
    }));

    let find_md = |uid: &str| {
        std::fs::read_dir(&md_dir)
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.path()))
            .find(|p| {
                p.extension().and_then(|e| e.to_str()) == Some("md")
                    && std::fs::read_to_string(p)
                        .map(|s| s.contains(uid))
                        .unwrap_or(false)
            })
            .unwrap()
    };

    let sibling_path = find_md(&sibling_uid);
    let sibling_text = std::fs::read_to_string(&sibling_path).unwrap();
    std::fs::write(
        &sibling_path,
        sibling_text.replace("Sibling task", "Sibling edited externally"),
    )
    .unwrap();
    wait_until_with_clock(
        &mut vcx,
        Duration::from_secs(5),
        MARKDOWN_FALLBACK_INTERVAL,
        "sibling dropped-event edit to refresh while detail is dirty",
        |vcx| {
            view.read_with(vcx, |w, _| {
                w.active_requests() == 0
                    && w.model().project_snapshot("md").is_some_and(|p| {
                        p.tasks.iter().any(|t| {
                            t.summary.uid == sibling_uid
                                && t.summary.title == "Sibling edited externally"
                        })
                    })
            })
        },
    );
    let (body_after_sibling, conflict_after_sibling) = view.read_with(&vcx, |w, cx| {
        let editor = w.detail_editor().expect("detail editor");
        (
            editor.body_textarea.read(cx).value().to_string(),
            editor.conflict.is_some(),
        )
    });
    assert_eq!(body_after_sibling, "Unsaved local draft text");
    assert!(!conflict_after_sibling);

    let open_path = find_md(&open_uid);
    let open_text = std::fs::read_to_string(&open_path).unwrap();
    std::fs::write(
        &open_path,
        open_text.replace("Original body", "External body edit"),
    )
    .unwrap();
    wait_until_with_clock(
        &mut vcx,
        Duration::from_secs(5),
        MARKDOWN_FALLBACK_INTERVAL,
        "open task dropped-event edit to surface conflict without dropping draft",
        |vcx| {
            view.read_with(vcx, |w, _| {
                w.active_requests() == 0 && w.detail_editor().is_some_and(|e| e.conflict.is_some())
            })
        },
    );
    let body_after_conflict = view.read_with(&vcx, |w, cx| {
        w.detail_editor()
            .expect("detail editor")
            .body_textarea
            .read(cx)
            .value()
            .to_string()
    });
    assert_eq!(body_after_conflict, "Unsaved local draft text");
}

#[cfg(unix)]
#[gpui::test]
fn markdown_fallback_aligns_with_task_path_filter_symlinks_and_tmp_names(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let md_dir = dir.path().join("md");
    let outside = dir.path().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    add_project(&home, "md", "MD", BackendKind::Markdown, &md_dir);

    let write_cfg = |exclude: &str| {
        std::fs::write(
            md_dir.join("project.toml"),
            format!(
                "[project]\nid = \"md\"\nname = \"Project md\"\nprefix = \"MD\"\n\n\
                 [tasks]\nexclude = {exclude}\n\n\
                 [workflow]\nstates = [\"todo\", \"doing\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]\n"
            ),
        )
        .unwrap();
    };
    let write_synthetic_task = |path: &Path, key: &str, title: &str| {
        let uid = cadet_core::TaskUid::generate().as_str().to_string();
        std::fs::write(
            path,
            format!(
                "---\nuid: {uid}\nkey: {key}\ntitle: {title}\nstate: todo\ncreated: 2026-08-10T00:00:00Z\nupdated: 2026-08-10T00:00:00Z\n---\nBody\n"
            ),
        )
        .unwrap();
        uid
    };

    write_cfg("[\"a.md\", \"z.md\", \"archive/**\"]");
    let shared_external = outside.join("shared.md");
    let shared_uid = write_synthetic_task(&shared_external, "MD-1", "Shared symlink task");
    std::os::unix::fs::symlink(&shared_external, md_dir.join("a.md")).unwrap();

    let config = DesktopConfig {
        cadet_home: home,
        enable_global_hotkeys: false,
        enable_watcher: true,
        watcher_poll_interval: None,
    };
    let (view, _handle, mut vcx) = open_window_with_silent_watcher(config, None, cx);
    wait_until(&mut vcx, Duration::from_secs(5), "initial load", |vcx| {
        view.read_with(vcx, |w, _| {
            w.model().workspace_loaded
                && w.active_requests() == 0
                && w.model()
                    .project_snapshot("md")
                    .is_some_and(|p| p.tasks.is_empty() && p.error.is_none())
        })
    });
    view.read_with(&vcx, |w, _| w.flush_watcher());

    std::os::unix::fs::symlink(&shared_external, md_dir.join("b.md")).unwrap();
    wait_until_with_clock(
        &mut vcx,
        Duration::from_secs(5),
        MARKDOWN_FALLBACK_INTERVAL,
        "included symlink b.md to appear despite earlier excluded symlink a.md",
        |vcx| {
            view.read_with(vcx, |w, _| {
                w.active_requests() == 0
                    && w.model()
                        .project_snapshot("md")
                        .is_some_and(|p| p.tasks.iter().any(|t| t.summary.uid == shared_uid))
            })
        },
    );

    let gen_before_rm_b = view.read_with(&vcx, |w, _| {
        w.model().project_gens.get("md").copied().unwrap_or(0)
    });
    std::fs::remove_file(md_dir.join("b.md")).unwrap();
    wait_until_with_clock(
        &mut vcx,
        Duration::from_secs(5),
        MARKDOWN_FALLBACK_INTERVAL,
        "removing included symlink b.md while excluded a.md stays to register pending deletion",
        |vcx| {
            view.read_with(vcx, |w, _| {
                w.active_requests() == 0
                    && w.model().project_gens.get("md").copied().unwrap_or(0) > gen_before_rm_b
                    && w.model()
                        .project_snapshot("md")
                        .is_some_and(|p| p.earliest_pending_since_ms.is_some())
            })
        },
    );

    std::fs::remove_file(md_dir.join("a.md")).unwrap();
    std::os::unix::fs::symlink(&shared_external, md_dir.join("b.md")).unwrap();
    wait_until_with_clock(
        &mut vcx,
        Duration::from_secs(5),
        MARKDOWN_FALLBACK_INTERVAL,
        "re-adding included symlink b.md to clear pending deletion before adding excluded z.md",
        |vcx| {
            view.read_with(vcx, |w, _| {
                w.active_requests() == 0
                    && w.model().project_snapshot("md").is_some_and(|p| {
                        p.earliest_pending_since_ms.is_none()
                            && p.tasks.iter().any(|t| t.summary.uid == shared_uid)
                    })
            })
        },
    );

    let gen_before_excluded = view.read_with(&vcx, |w, _| {
        w.model().project_gens.get("md").copied().unwrap_or(0)
    });
    std::os::unix::fs::symlink(&shared_external, md_dir.join("z.md")).unwrap();
    std::fs::write(md_dir.join(".hidden.md"), "---\nstate: todo\n---\nHidden\n").unwrap();
    std::fs::write(md_dir.join(".save.md.tmp"), "---\nstate: todo\n---\nTmp\n").unwrap();
    std::fs::write(md_dir.join("draft.md.tmp"), "---\nstate: todo\n---\nTmp\n").unwrap();
    std::fs::write(
        md_dir.join("draft.md.tmp.1"),
        "---\nstate: todo\n---\nTmp\n",
    )
    .unwrap();
    std::fs::create_dir_all(md_dir.join("archive")).unwrap();
    let archived_path = md_dir.join("archive/hidden.md");
    let archived_uid = write_synthetic_task(&archived_path, "MD-2", "Archived task");
    for _ in 0..3 {
        vcx.executor().advance_clock(MARKDOWN_FALLBACK_INTERVAL);
        vcx.run_until_parked();
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        view.read_with(&vcx, |w, _| {
            w.model().project_gens.get("md").copied().unwrap_or(0)
        }),
        gen_before_excluded,
        "excluded symlink, excluded folder, dotfiles, and temp files must not trigger refreshes"
    );

    let gen_before_rm_b2 = view.read_with(&vcx, |w, _| {
        w.model().project_gens.get("md").copied().unwrap_or(0)
    });
    std::fs::remove_file(md_dir.join("b.md")).unwrap();
    wait_until_with_clock(
        &mut vcx,
        Duration::from_secs(5),
        MARKDOWN_FALLBACK_INTERVAL,
        "removing included symlink b.md while excluded z.md stays to register pending deletion",
        |vcx| {
            view.read_with(vcx, |w, _| {
                w.active_requests() == 0
                    && w.model().project_gens.get("md").copied().unwrap_or(0) > gen_before_rm_b2
                    && w.model()
                        .project_snapshot("md")
                        .is_some_and(|p| p.earliest_pending_since_ms.is_some())
            })
        },
    );

    std::os::unix::fs::symlink(&shared_external, md_dir.join("b.md")).unwrap();
    wait_until_with_clock(
        &mut vcx,
        Duration::from_secs(5),
        MARKDOWN_FALLBACK_INTERVAL,
        "restoring b.md to clear pending deletion before filter-crossing move test",
        |vcx| {
            view.read_with(vcx, |w, _| {
                w.active_requests() == 0
                    && w.model()
                        .project_snapshot("md")
                        .is_some_and(|p| p.earliest_pending_since_ms.is_none())
            })
        },
    );

    let tmp_file_uid = write_synthetic_task(&md_dir.join("notes.tmp.md"), "MD-3", "Notes tmp task");
    std::fs::create_dir_all(md_dir.join("folder.tmp")).unwrap();
    let tmp_dir_uid = write_synthetic_task(
        &md_dir.join("folder.tmp/task.md"),
        "MD-4",
        "Folder tmp task",
    );
    wait_until_with_clock(
        &mut vcx,
        Duration::from_secs(5),
        MARKDOWN_FALLBACK_INTERVAL,
        "notes.tmp.md and folder.tmp/task.md to be recovered",
        |vcx| {
            view.read_with(vcx, |w, _| {
                w.active_requests() == 0
                    && w.model().project_snapshot("md").is_some_and(|p| {
                        p.tasks.iter().any(|t| t.summary.uid == tmp_file_uid)
                            && p.tasks.iter().any(|t| t.summary.uid == tmp_dir_uid)
                    })
            })
        },
    );

    let active_path = md_dir.join("active-moved.md");
    std::fs::rename(&archived_path, &active_path).unwrap();
    wait_until_with_clock(
        &mut vcx,
        Duration::from_secs(5),
        MARKDOWN_FALLBACK_INTERVAL,
        "filter-crossing move into included path to appear",
        |vcx| {
            view.read_with(vcx, |w, _| {
                w.active_requests() == 0
                    && w.model().project_snapshot("md").is_some_and(|p| {
                        p.tasks.iter().any(|t| t.summary.uid == archived_uid)
                            && p.known_paths.contains(&active_path)
                    })
            })
        },
    );

    let gen_before_move_out = view.read_with(&vcx, |w, _| {
        w.model().project_gens.get("md").copied().unwrap_or(0)
    });
    std::fs::rename(&active_path, &archived_path).unwrap();
    wait_until_with_clock(
        &mut vcx,
        Duration::from_secs(5),
        MARKDOWN_FALLBACK_INTERVAL,
        "filter-crossing move back into excluded path to register pending deletion",
        |vcx| {
            view.read_with(vcx, |w, _| {
                w.active_requests() == 0
                    && w.model().project_gens.get("md").copied().unwrap_or(0) > gen_before_move_out
                    && w.model()
                        .project_snapshot("md")
                        .is_some_and(|p| p.earliest_pending_since_ms.is_some())
            })
        },
    );

    write_cfg("[\"a.md\", \"z.md\"]");
    wait_until_with_clock(
        &mut vcx,
        Duration::from_secs(5),
        MARKDOWN_FALLBACK_INTERVAL,
        "project.toml filter update to expose archive/hidden.md and clear pending deletion",
        |vcx| {
            view.read_with(vcx, |w, _| {
                w.active_requests() == 0
                    && w.model().project_snapshot("md").is_some_and(|p| {
                        p.earliest_pending_since_ms.is_none()
                            && p.tasks.iter().any(|t| t.summary.uid == archived_uid)
                            && p.known_paths.contains(&archived_path)
                    })
            })
        },
    );

    write_cfg("[\"a.md\", \"z.md\", \"archive/**\"]");
    wait_until_with_clock(
        &mut vcx,
        Duration::from_secs(5),
        MARKDOWN_FALLBACK_INTERVAL,
        "project.toml filter update re-excluding archive/** to drop archive/hidden.md immediately",
        |vcx| {
            view.read_with(vcx, |w, _| {
                w.active_requests() == 0
                    && w.model()
                        .project_snapshot("md")
                        .is_some_and(|p| !p.tasks.iter().any(|t| t.summary.uid == archived_uid))
            })
        },
    );
}
