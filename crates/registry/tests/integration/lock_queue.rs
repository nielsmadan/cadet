use cadet_registry::{lock_project_for, lock_project_shared_for};
use std::fs::{File, TryLockError};
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn queue_dir(home: &Path, project_id: &str) -> std::path::PathBuf {
    let name = blake3::hash(project_id.as_bytes()).to_hex();
    home.join("locks").join(format!("{name}.queue"))
}

fn live_ticket_count(queue: &Path) -> usize {
    let Ok(entries) = std::fs::read_dir(queue) else {
        return 0;
    };
    entries
        .filter_map(Result::ok)
        .filter(|e| !e.file_name().to_string_lossy().starts_with('.'))
        .count()
}

fn wait_until(timeout: Duration, mut cond: impl FnMut() -> bool) {
    let deadline = Instant::now() + timeout;
    while !cond() {
        assert!(
            Instant::now() < deadline,
            "condition not met within {timeout:?}"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn append_line(path: &Path, line: &str) {
    let mut f = File::options()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    writeln!(f, "{line}").unwrap();
}

fn read_lines(path: &Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

#[test]
fn helper_entry() {
    let Ok(mode) = std::env::var("CADET_LOCK_HELPER_MODE") else {
        return;
    };
    let home = std::path::PathBuf::from(std::env::var("CADET_LOCK_HELPER_HOME").unwrap());
    let project = std::env::var("CADET_LOCK_HELPER_PROJECT").unwrap();
    let out = std::path::PathBuf::from(std::env::var("CADET_LOCK_HELPER_OUT").unwrap());
    let id = std::env::var("CADET_LOCK_HELPER_ID").unwrap();
    if mode == "acquire_and_append" {
        let _lock = lock_project_for(&home, &project, Duration::from_secs(10), |_| {}).unwrap();
        append_line(&out, &id);
    }
}

fn spawn_helper(home: &Path, project: &str, out: &Path, id: &str) -> std::process::Child {
    let exe = std::env::current_exe().unwrap();
    Command::new(exe)
        .arg("--exact")
        .arg("lock_queue::helper_entry")
        .arg("--nocapture")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .env("CADET_LOCK_HELPER_MODE", "acquire_and_append")
        .env("CADET_LOCK_HELPER_HOME", home)
        .env("CADET_LOCK_HELPER_PROJECT", project)
        .env("CADET_LOCK_HELPER_OUT", out)
        .env("CADET_LOCK_HELPER_ID", id)
        .spawn()
        .unwrap()
}

#[test]
fn thread_waiters_get_turns_in_arrival_order_and_exclude_each_other() {
    let home = tempfile::tempdir().unwrap();
    let queue = queue_dir(home.path(), "p");
    let main_lock = lock_project_for(home.path(), "p", Duration::from_secs(5), |_| {}).unwrap();

    let order = Arc::new(Mutex::new(Vec::new()));
    let active = Arc::new(AtomicUsize::new(0));
    let mut handles = Vec::new();

    for i in 0..5 {
        let h_path = home.path().to_path_buf();
        let order = Arc::clone(&order);
        let active = Arc::clone(&active);
        handles.push(std::thread::spawn(move || {
            let _lock = lock_project_for(&h_path, "p", Duration::from_secs(10), |_| {}).unwrap();
            assert_eq!(
                active.fetch_add(1, Ordering::SeqCst),
                0,
                "two threads held lock simultaneously"
            );
            std::thread::sleep(Duration::from_millis(5));
            order.lock().unwrap().push(i);
            active.fetch_sub(1, Ordering::SeqCst);
        }));
        wait_until(Duration::from_secs(5), || {
            live_ticket_count(&queue) == i + 1
        });
    }

    drop(main_lock);
    for h in handles {
        h.join().unwrap();
    }

    assert_eq!(*order.lock().unwrap(), vec![0, 1, 2, 3, 4]);
    assert_eq!(live_ticket_count(&queue), 0);
}

#[test]
fn process_waiters_get_turns_in_arrival_order() {
    let home = tempfile::tempdir().unwrap();
    let queue = queue_dir(home.path(), "p");
    let out = home.path().join("order.txt");
    let main_lock = lock_project_for(home.path(), "p", Duration::from_secs(5), |_| {}).unwrap();

    let mut children = Vec::new();
    for i in 0..5 {
        children.push(spawn_helper(home.path(), "p", &out, &i.to_string()));
        wait_until(Duration::from_secs(5), || {
            live_ticket_count(&queue) == i + 1
        });
    }

    drop(main_lock);
    for mut c in children {
        assert!(c.wait().unwrap().success());
    }

    assert_eq!(read_lines(&out), vec!["0", "1", "2", "3", "4"]);
}

#[test]
fn returning_holder_stands_behind_existing_waiters() {
    let home = tempfile::tempdir().unwrap();
    let queue = queue_dir(home.path(), "p");
    let main_lock = lock_project_for(home.path(), "p", Duration::from_secs(5), |_| {}).unwrap();
    let order = Arc::new(Mutex::new(Vec::new()));

    let h_a = home.path().to_path_buf();
    let o_a = Arc::clone(&order);
    let a = std::thread::spawn(move || {
        let lock = lock_project_for(&h_a, "p", Duration::from_secs(5), |_| {}).unwrap();
        o_a.lock().unwrap().push("A1");
        drop(lock);
        let _lock2 = lock_project_for(&h_a, "p", Duration::from_secs(5), |_| {}).unwrap();
        o_a.lock().unwrap().push("A2");
    });
    wait_until(Duration::from_secs(5), || live_ticket_count(&queue) == 1);

    let h_b = home.path().to_path_buf();
    let o_b = Arc::clone(&order);
    let b = std::thread::spawn(move || {
        let _lock = lock_project_for(&h_b, "p", Duration::from_secs(5), |_| {}).unwrap();
        o_b.lock().unwrap().push("B1");
    });
    wait_until(Duration::from_secs(5), || live_ticket_count(&queue) == 2);

    drop(main_lock);
    a.join().unwrap();
    b.join().unwrap();

    assert_eq!(*order.lock().unwrap(), vec!["A1", "B1", "A2"]);
}

#[test]
fn sigkill_waiter_does_not_block_next_waiter() {
    let home = tempfile::tempdir().unwrap();
    let queue = queue_dir(home.path(), "p");
    let out = home.path().join("order.txt");
    let main_lock = lock_project_for(home.path(), "p", Duration::from_secs(5), |_| {}).unwrap();

    let mut c1 = spawn_helper(home.path(), "p", &out, "1");
    wait_until(Duration::from_secs(5), || live_ticket_count(&queue) == 1);

    let mut c2 = spawn_helper(home.path(), "p", &out, "2");
    wait_until(Duration::from_secs(5), || live_ticket_count(&queue) == 2);

    c1.kill().unwrap();
    let _ = c1.wait().unwrap();

    drop(main_lock);
    assert!(c2.wait().unwrap().success());
    assert_eq!(read_lines(&out), vec!["2"]);
}

#[cfg(unix)]
#[test]
fn stopped_waiter_is_passed_in_bounded_time() {
    let home = tempfile::tempdir().unwrap();
    let queue = queue_dir(home.path(), "p");
    let out = home.path().join("order.txt");
    let main_lock = lock_project_for(home.path(), "p", Duration::from_secs(5), |_| {}).unwrap();

    let mut c1 = spawn_helper(home.path(), "p", &out, "1");
    wait_until(Duration::from_secs(5), || live_ticket_count(&queue) == 1);

    let stop_status = Command::new("/bin/kill")
        .arg("-STOP")
        .arg(c1.id().to_string())
        .stdin(Stdio::null())
        .status()
        .unwrap();
    assert!(stop_status.success());

    let mut c2 = spawn_helper(home.path(), "p", &out, "2");
    wait_until(Duration::from_secs(5), || live_ticket_count(&queue) == 2);

    let mut c3 = spawn_helper(home.path(), "p", &out, "3");
    wait_until(Duration::from_secs(5), || live_ticket_count(&queue) == 3);

    drop(main_lock);
    wait_until(Duration::from_secs(5), || c2.try_wait().unwrap().is_some());
    assert!(c2.wait().unwrap().success());
    wait_until(Duration::from_secs(5), || c3.try_wait().unwrap().is_some());
    assert!(c3.wait().unwrap().success());
    assert_eq!(live_ticket_count(&queue), 0);

    let cont_status = Command::new("/bin/kill")
        .arg("-CONT")
        .arg(c1.id().to_string())
        .stdin(Stdio::null())
        .status()
        .unwrap();
    assert!(cont_status.success());
    assert!(c1.wait().unwrap().success());

    assert_eq!(read_lines(&out), vec!["2", "3", "1"]);
}

#[test]
fn timed_out_waiter_leaves_queue_immediately() {
    let home = tempfile::tempdir().unwrap();
    let queue = queue_dir(home.path(), "p");
    let main_lock = lock_project_for(home.path(), "p", Duration::from_secs(5), |_| {}).unwrap();

    let h1 = home.path().to_path_buf();
    let t1 =
        std::thread::spawn(move || lock_project_for(&h1, "p", Duration::from_millis(80), |_| {}));
    wait_until(Duration::from_secs(5), || live_ticket_count(&queue) == 1);

    let h2 = home.path().to_path_buf();
    let t2 = std::thread::spawn(move || {
        lock_project_for(&h2, "p", Duration::from_secs(5), |_| {}).unwrap();
    });
    wait_until(Duration::from_secs(5), || live_ticket_count(&queue) == 2);

    let err = t1.join().unwrap().unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
    assert_eq!(live_ticket_count(&queue), 1);

    drop(main_lock);
    t2.join().unwrap();
}

#[test]
fn locks_dir_is_clean_after_concurrent_churn_and_timeouts() {
    let home = tempfile::tempdir().unwrap();
    let mut handles = Vec::new();
    for t in 0..8 {
        let h = home.path().to_path_buf();
        handles.push(std::thread::spawn(move || {
            for i in 0..25 {
                let limit = if (t + i) % 7 == 0 {
                    Duration::from_millis(5)
                } else {
                    Duration::from_secs(5)
                };
                if let Ok(_lock) = lock_project_for(&h, "p", limit, |_| {}) {
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }

    assert_locks_dir_clean(home.path(), "p");
}

fn assert_locks_dir_clean(home: &Path, project_id: &str) {
    let mut entries: Vec<_> = std::fs::read_dir(home.join("locks"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
        .collect();
    entries.sort();
    let hash = blake3::hash(project_id.as_bytes()).to_hex().to_string();
    let mut expected = vec![hash.clone(), format!("{hash}.queue")];
    expected.sort();
    assert_eq!(entries, expected);
    assert_eq!(
        std::fs::read_dir(queue_dir(home, project_id))
            .unwrap()
            .count(),
        0
    );
}

#[test]
fn old_style_waiter_beside_queue_never_holds_lock_simultaneously() {
    let home = tempfile::tempdir().unwrap();
    let lock_name = blake3::hash(b"p").to_hex().to_string();
    let lock_path = home.path().join("locks").join(&lock_name);
    let counter_path = home.path().join("counter");
    std::fs::write(&counter_path, "0").unwrap();

    let active = Arc::new(AtomicUsize::new(0));
    let total = Arc::new(AtomicUsize::new(0));
    let done = Arc::new(AtomicBool::new(false));
    let mut handles = Vec::new();

    for _ in 0..4 {
        let h = home.path().to_path_buf();
        let c = counter_path.clone();
        let a = Arc::clone(&active);
        let tot = Arc::clone(&total);
        handles.push(std::thread::spawn(move || {
            for _ in 0..15 {
                let _lock = lock_project_for(&h, "p", Duration::from_secs(10), |_| {}).unwrap();
                assert_eq!(a.fetch_add(1, Ordering::SeqCst), 0);
                let n: usize = std::fs::read_to_string(&c).unwrap().trim().parse().unwrap();
                std::thread::sleep(Duration::from_millis(2));
                std::fs::write(&c, (n + 1).to_string()).unwrap();
                tot.fetch_add(1, Ordering::SeqCst);
                a.fetch_sub(1, Ordering::SeqCst);
            }
        }));
    }

    for _ in 0..2 {
        let lp = lock_path.clone();
        let c = counter_path.clone();
        let a = Arc::clone(&active);
        let tot = Arc::clone(&total);
        let d = Arc::clone(&done);
        handles.push(std::thread::spawn(move || {
            while !d.load(Ordering::Relaxed) {
                let Ok(file) = File::options()
                    .write(true)
                    .create(true)
                    .truncate(false)
                    .open(&lp)
                else {
                    std::thread::sleep(Duration::from_millis(2));
                    continue;
                };
                match file.try_lock() {
                    Ok(()) => {
                        assert_eq!(a.fetch_add(1, Ordering::SeqCst), 0);
                        let n: usize = std::fs::read_to_string(&c).unwrap().trim().parse().unwrap();
                        std::thread::sleep(Duration::from_millis(2));
                        std::fs::write(&c, (n + 1).to_string()).unwrap();
                        tot.fetch_add(1, Ordering::SeqCst);
                        a.fetch_sub(1, Ordering::SeqCst);
                        drop(file);
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(TryLockError::WouldBlock) => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(TryLockError::Error(e)) => panic!("unexpected error: {e}"),
                }
            }
        }));
    }

    for h in handles.drain(..4) {
        h.join().unwrap();
    }
    done.store(true, Ordering::Relaxed);
    for h in handles {
        h.join().unwrap();
    }

    let final_count: usize = std::fs::read_to_string(&counter_path)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert_eq!(final_count, total.load(Ordering::SeqCst));
    assert!(final_count >= 60);
}

#[test]
fn counter_file_shows_no_lost_updates_under_load() {
    let home = tempfile::tempdir().unwrap();
    let counter_path = home.path().join("counter");
    std::fs::write(&counter_path, "0").unwrap();

    let mut handles = Vec::new();
    for _ in 0..10 {
        let h = home.path().to_path_buf();
        let c = counter_path.clone();
        handles.push(std::thread::spawn(move || {
            for _ in 0..10 {
                let _lock = lock_project_for(&h, "p", Duration::from_secs(10), |_| {}).unwrap();
                let n: usize = std::fs::read_to_string(&c).unwrap().trim().parse().unwrap();
                std::thread::sleep(Duration::from_millis(1));
                std::fs::write(&c, (n + 1).to_string()).unwrap();
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }

    let final_count: usize = std::fs::read_to_string(&counter_path)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert_eq!(final_count, 100);
}

#[test]
fn falls_back_to_polling_when_queue_dir_is_unwritable_and_respects_zero_limit() {
    let home = tempfile::tempdir().unwrap();
    let locks = home.path().join("locks");
    std::fs::create_dir_all(&locks).unwrap();
    let queue = queue_dir(home.path(), "p");
    std::fs::write(&queue, "not a dir").unwrap();

    let lock = lock_project_for(home.path(), "p", Duration::from_secs(1), |_| {}).unwrap();
    let err = lock_project_for(home.path(), "p", Duration::ZERO, |_| {}).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
    drop(lock);

    let _lock2 = lock_project_for(home.path(), "p", Duration::from_secs(1), |_| {}).unwrap();
    let _lock3 = lock_project_for(home.path(), "p2", Duration::ZERO, |_| {}).unwrap();
}

#[test]
fn on_wait_fires_once_when_queued_and_never_when_uncontended() {
    let home = tempfile::tempdir().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let c = Arc::clone(&calls);
    let lock = lock_project_for(home.path(), "p", Duration::from_secs(2), |_| {
        c.fetch_add(1, Ordering::SeqCst);
    })
    .unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    let h = home.path().to_path_buf();
    let c2 = Arc::clone(&calls);
    let t = std::thread::spawn(move || {
        lock_project_for(&h, "p", Duration::from_secs(2), |_| {
            c2.fetch_add(1, Ordering::SeqCst);
        })
        .unwrap();
    });
    wait_until(Duration::from_secs(2), || calls.load(Ordering::SeqCst) == 1);
    drop(lock);
    t.join().unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[test]
fn concurrent_tmp_removal_retries_without_falling_back() {
    let home = tempfile::tempdir().unwrap();
    let queue = queue_dir(home.path(), "p");
    let main_lock = lock_project_for(home.path(), "p", Duration::from_secs(5), |_| {}).unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let stop_racer = Arc::clone(&stop);
    let q_racer = queue.clone();
    let racer = std::thread::spawn(move || {
        let mut tmp_removed = 0;
        while !stop_racer.load(Ordering::Relaxed) && tmp_removed < 2 {
            if let Ok(entries) = std::fs::read_dir(&q_racer) {
                for entry in entries.flatten() {
                    if entry.file_name().to_string_lossy().starts_with(".tmp-")
                        && std::fs::remove_file(entry.path()).is_ok()
                    {
                        tmp_removed += 1;
                    }
                }
            }
            std::thread::yield_now();
        }
    });

    let h = home.path().to_path_buf();
    let waiter = std::thread::spawn(move || {
        lock_project_for(&h, "p", Duration::from_secs(5), |_| {}).unwrap();
    });

    wait_until(Duration::from_secs(5), || live_ticket_count(&queue) == 1);
    stop.store(true, Ordering::Relaxed);
    racer.join().unwrap();
    drop(main_lock);
    waiter.join().unwrap();
}

#[cfg(unix)]
#[test]
fn briefly_stopped_head_keeps_its_place() {
    let home = tempfile::tempdir().unwrap();
    let queue = queue_dir(home.path(), "p");
    let out = home.path().join("order.txt");
    let main_lock = lock_project_for(home.path(), "p", Duration::from_secs(5), |_| {}).unwrap();

    let mut c1 = spawn_helper(home.path(), "p", &out, "1");
    wait_until(Duration::from_secs(5), || live_ticket_count(&queue) == 1);

    let stop_status = Command::new("/bin/kill")
        .arg("-STOP")
        .arg(c1.id().to_string())
        .stdin(Stdio::null())
        .status()
        .unwrap();
    assert!(stop_status.success());

    let mut c2 = spawn_helper(home.path(), "p", &out, "2");
    wait_until(Duration::from_secs(5), || live_ticket_count(&queue) == 2);

    drop(main_lock);
    std::thread::sleep(Duration::from_millis(750));

    let cont_status = Command::new("/bin/kill")
        .arg("-CONT")
        .arg(c1.id().to_string())
        .stdin(Stdio::null())
        .status()
        .unwrap();
    assert!(cont_status.success());

    assert!(c1.wait().unwrap().success());
    assert!(c2.wait().unwrap().success());
    assert_eq!(read_lines(&out), vec!["1", "2"]);
}

#[test]
fn leftover_tmp_file_is_swept_on_next_contended_use() {
    let home = tempfile::tempdir().unwrap();
    let queue = queue_dir(home.path(), "p");
    std::fs::create_dir_all(&queue).unwrap();
    std::fs::write(queue.join(".tmp-stale-dead"), "").unwrap();

    let main_lock = lock_project_for(home.path(), "p", Duration::from_secs(5), |_| {}).unwrap();
    let h = home.path().to_path_buf();
    let waiter = std::thread::spawn(move || {
        lock_project_for(&h, "p", Duration::from_secs(5), |_| {}).unwrap();
    });
    wait_until(Duration::from_secs(5), || live_ticket_count(&queue) == 1);
    drop(main_lock);
    waiter.join().unwrap();

    assert_locks_dir_clean(home.path(), "p");
}

#[cfg(unix)]
#[test]
fn live_waiters_behind_a_stopped_head_keep_their_order() {
    let home = tempfile::tempdir().unwrap();
    let queue = queue_dir(home.path(), "p");
    let out = home.path().join("order.txt");
    let main_lock = lock_project_for(home.path(), "p", Duration::from_secs(5), |_| {}).unwrap();

    let mut stopped = spawn_helper(home.path(), "p", &out, "stopped");
    wait_until(Duration::from_secs(5), || live_ticket_count(&queue) == 1);
    let stop_status = Command::new("/bin/kill")
        .arg("-STOP")
        .arg(stopped.id().to_string())
        .status()
        .unwrap();
    assert!(stop_status.success());

    let mut first = spawn_helper(home.path(), "p", &out, "first");
    wait_until(Duration::from_secs(5), || live_ticket_count(&queue) == 2);
    std::thread::sleep(Duration::from_millis(300));
    let mut second = spawn_helper(home.path(), "p", &out, "second");
    wait_until(Duration::from_secs(5), || live_ticket_count(&queue) == 3);
    // Released just after `first` last found the lock busy and before `second` looks again.
    std::thread::sleep(Duration::from_millis(850));
    drop(main_lock);

    let first_done = first.wait().unwrap().success();
    let second_done = second.wait().unwrap().success();
    stopped.kill().unwrap();
    stopped.wait().unwrap();
    assert!(first_done && second_done);
    assert_eq!(read_lines(&out), vec!["first", "second"]);
}

#[test]
fn shared_readers_overlap_without_waiting() {
    let home = tempfile::tempdir().unwrap();
    let barrier = Arc::new(std::sync::Barrier::new(4));
    let waited = Arc::new(AtomicUsize::new(0));
    let mut handles = Vec::new();
    for _ in 0..4 {
        let h = home.path().to_path_buf();
        let b = Arc::clone(&barrier);
        let w = Arc::clone(&waited);
        handles.push(std::thread::spawn(move || {
            let _lock = lock_project_shared_for(&h, "p", Duration::from_secs(5), |_| {
                w.fetch_add(1, Ordering::SeqCst);
            })
            .unwrap();
            b.wait();
        }));
    }
    for handle in handles {
        handle.join().unwrap();
    }
    assert_eq!(waited.load(Ordering::SeqCst), 0);
    assert!(!queue_dir(home.path(), "p").exists());
}

#[test]
fn queued_legacy_writer_blocks_later_shared_readers_from_starving_it() {
    let home = tempfile::tempdir().unwrap();
    let queue = queue_dir(home.path(), "p");
    let order = Arc::new(Mutex::new(Vec::new()));

    let reader1 =
        lock_project_shared_for(home.path(), "p", Duration::from_secs(5), |_| {}).unwrap();

    // Exclusive writer uses the legacy ticket format (no `-r` suffix).
    let h_w = home.path().to_path_buf();
    let o_w = Arc::clone(&order);
    let writer = std::thread::spawn(move || {
        let _lock = lock_project_for(&h_w, "p", Duration::from_secs(5), |_| {}).unwrap();
        o_w.lock().unwrap().push("writer");
        std::thread::sleep(Duration::from_millis(10));
    });
    wait_until(Duration::from_secs(5), || live_ticket_count(&queue) == 1);

    let h_r2 = home.path().to_path_buf();
    let o_r2 = Arc::clone(&order);
    let reader2 = std::thread::spawn(move || {
        let _lock = lock_project_shared_for(&h_r2, "p", Duration::from_secs(5), |_| {}).unwrap();
        o_r2.lock().unwrap().push("reader2");
    });
    wait_until(Duration::from_secs(5), || live_ticket_count(&queue) == 2);

    drop(reader1);
    writer.join().unwrap();
    reader2.join().unwrap();

    assert_eq!(*order.lock().unwrap(), vec!["writer", "reader2"]);
    assert_locks_dir_clean(home.path(), "p");
}

#[test]
fn contiguous_queued_readers_wake_together_ahead_of_next_writer() {
    let home = tempfile::tempdir().unwrap();
    let queue = queue_dir(home.path(), "p");
    let writer1 = lock_project_for(home.path(), "p", Duration::from_secs(5), |_| {}).unwrap();

    let barrier = Arc::new(std::sync::Barrier::new(3));
    let events = Arc::new(Mutex::new(Vec::new()));
    let mut readers = Vec::new();
    for i in 0..3 {
        let h = home.path().to_path_buf();
        let b = Arc::clone(&barrier);
        let e = Arc::clone(&events);
        readers.push(std::thread::spawn(move || {
            let _lock = lock_project_shared_for(&h, "p", Duration::from_secs(5), |_| {}).unwrap();
            b.wait();
            e.lock().unwrap().push("reader");
        }));
        wait_until(Duration::from_secs(5), || {
            live_ticket_count(&queue) == i + 1
        });
    }

    let h_w2 = home.path().to_path_buf();
    let e_w2 = Arc::clone(&events);
    let writer2 = std::thread::spawn(move || {
        let _lock = lock_project_for(&h_w2, "p", Duration::from_secs(5), |_| {}).unwrap();
        e_w2.lock().unwrap().push("writer2");
    });
    wait_until(Duration::from_secs(5), || live_ticket_count(&queue) == 4);

    drop(writer1);
    for r in readers {
        r.join().unwrap();
    }
    writer2.join().unwrap();

    assert_eq!(
        *events.lock().unwrap(),
        vec!["reader", "reader", "reader", "writer2"]
    );
    assert_locks_dir_clean(home.path(), "p");
}

#[test]
fn shared_to_exclusive_fallback_honors_one_total_deadline() {
    let zero_home = tempfile::tempdir().unwrap();
    let shared_holder =
        lock_project_shared_for(zero_home.path(), "p", Duration::from_secs(5), |_| {}).unwrap();
    let first =
        lock_project_shared_for(zero_home.path(), "p", Duration::from_secs(5), |_| {}).unwrap();
    drop(first);

    let mut zero_waited = false;
    let zero_err = lock_project_for(zero_home.path(), "p", Duration::ZERO, |_| {
        zero_waited = true;
    })
    .unwrap_err();
    assert_eq!(zero_err.kind(), std::io::ErrorKind::TimedOut);
    assert!(!zero_waited);
    assert!(!queue_dir(zero_home.path(), "p").exists());
    drop(shared_holder);

    let pos_home = tempfile::tempdir().unwrap();
    let shared_holder =
        lock_project_shared_for(pos_home.path(), "p", Duration::from_secs(5), |_| {}).unwrap();
    let first =
        lock_project_shared_for(pos_home.path(), "p", Duration::from_secs(5), |_| {}).unwrap();
    drop(first);

    let remaining = Duration::from_millis(80);
    let mut observed_limit = None;
    let start = Instant::now();
    let pos_err = lock_project_for(pos_home.path(), "p", remaining, |limit| {
        observed_limit = Some(limit);
    })
    .unwrap_err();
    let elapsed = start.elapsed();

    assert_eq!(pos_err.kind(), std::io::ErrorKind::TimedOut);
    assert_eq!(observed_limit, Some(remaining));
    assert!(
        elapsed >= remaining,
        "fallback timed out before remaining budget: {elapsed:?}"
    );
    drop(shared_holder);
    assert_locks_dir_clean(pos_home.path(), "p");
}

#[test]
fn stalled_shared_head_is_passed_without_evicting_live_writer_behind_it() {
    let home = tempfile::tempdir().unwrap();
    let queue = queue_dir(home.path(), "p");
    let main_lock = lock_project_for(home.path(), "p", Duration::from_secs(5), |_| {}).unwrap();

    std::fs::create_dir_all(&queue).unwrap();
    let stalled_path = queue.join("00000000000000000000-0000000000-00000000-r");
    let stalled_file = std::fs::File::options()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&stalled_path)
        .unwrap();
    stalled_file.try_lock().unwrap();

    let order = Arc::new(Mutex::new(Vec::new()));
    let h_w = home.path().to_path_buf();
    let o_w = Arc::clone(&order);
    let writer = std::thread::spawn(move || {
        let _lock = lock_project_for(&h_w, "p", Duration::from_secs(5), |_| {}).unwrap();
        o_w.lock().unwrap().push("writer");
        std::thread::sleep(Duration::from_millis(80));
    });
    wait_until(Duration::from_secs(5), || live_ticket_count(&queue) == 2);

    let h_r = home.path().to_path_buf();
    let o_r = Arc::clone(&order);
    let reader = std::thread::spawn(move || {
        let _lock = lock_project_shared_for(&h_r, "p", Duration::from_secs(5), |_| {}).unwrap();
        o_r.lock().unwrap().push("reader");
    });
    wait_until(Duration::from_secs(5), || live_ticket_count(&queue) == 3);

    drop(main_lock);
    writer.join().unwrap();
    reader.join().unwrap();

    assert!(!stalled_path.exists());
    assert_eq!(*order.lock().unwrap(), vec!["writer", "reader"]);
    drop(stalled_file);
    assert_locks_dir_clean(home.path(), "p");
}
