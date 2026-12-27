use cadet_backend_local_db::{LocalDbBackend, Place};
use cadet_desktop::DesktopConfig;
use cadet_desktop::service::{CadetService, CadetWorker, CreateDraft};
use cadet_desktop::window::CadetWindow;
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
