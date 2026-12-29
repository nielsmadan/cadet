import os
from pathlib import Path
import re
import signal
import subprocess
from tempfile import TemporaryDirectory
from time import monotonic, sleep


NOTICE = (
    "test one_project_that_is_not_available_leaves_the_others_editable "
    "has been running for over 60 seconds"
)


def sample_sources(check_pid):
    listing = subprocess.run(
        ["/bin/ps", "-axww", "-o", "pid=,ppid=,comm="],
        stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=5, check=True,
    )
    processes = [line.split(maxsplit=2) for line in listing.stdout.splitlines()]
    descendants = {check_pid}
    while True:
        children = {int(pid) for pid, parent, _ in processes if int(parent) in descendants}
        if children <= descendants:
            break
        descendants.update(children)
    test_processes = []
    for pid, _, command in processes:
        name = Path(command).name
        if int(pid) in descendants and re.fullmatch(r"sources-[0-9a-f]{7,16}", name):
            test_processes.append((int(pid), name))
    if len(test_processes) != 1:
        print(f"Expected one sources test process under just check, found {len(test_processes)}.", flush=True)
        return
    pid, name = test_processes[0]
    try:
        if os.getpgid(pid) != check_pid:
            print(f"Sources PID {pid} is outside the check process group.", flush=True)
            return
    except ProcessLookupError:
        print(f"Sources PID {pid} exited before sampling.", flush=True)
        return
    with TemporaryDirectory() as capture:
        path = Path(capture) / "sources-sample.txt"
        try:
            subprocess.run(
                ["/usr/bin/sample", str(pid), "3", "10", "-mayDie", "-file", str(path)],
                stdin=subprocess.DEVNULL, timeout=90, check=True,
            )
        except subprocess.TimeoutExpired as err:
            print(f"Sampling PID {pid} exceeded {err.timeout} seconds.", flush=True)
        if not path.is_file():
            print(f"The sampler produced no report for PID {pid}.", flush=True)
            return
        report = path.read_text(errors="replace")
        header = rf"^Process:\s+{re.escape(name)}[0-9a-f]* \[{pid}\]$"
        if not re.search(header, report, re.MULTILINE):
            print(f"The sample report did not match {name} PID {pid}.", flush=True)
            return
        print(report, end="", flush=True)


def stop(check):
    try:
        os.killpg(check.pid, signal.SIGTERM)
    except ProcessLookupError:
        pass
    check.wait(timeout=10)
    deadline = monotonic() + 5
    while monotonic() < deadline:
        try:
            os.killpg(check.pid, 0)
        except ProcessLookupError:
            return
        sleep(0.05)
    raise RuntimeError(f"Process group {check.pid} did not exit after sampling.")


def run(check_command):
    check = subprocess.Popen(
        check_command, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT, text=True, errors="replace", start_new_session=True,
    )
    try:
        with check.stdout:
            for line in check.stdout:
                print(line, end="", flush=True)
                if NOTICE in line:
                    sample_sources(check.pid)
                    return 1
        return check.wait(timeout=10)
    finally:
        if check.returncode is None:
            stop(check)


if __name__ == "__main__":
    raise SystemExit(run(["just", "check"]))
