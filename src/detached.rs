//! A remote engine that outlives its SSH connection.
//!
//! A laptop that moves to another network drops its connections. An engine
//! whose pipes ran through ssh then lost its messages and answers, and
//! nobody could tell whether a message had reached it. Over SSH, Lejce
//! therefore runs the engine detached on the remote machine, in a folder of
//! its own (`~/.cache/lejce/runs/<id>`):
//!
//! - `in`: the engine's input. Lejce appends each line, and a `tail -f`
//!   feeds the file to the engine through the fifo `fifo`, so the engine
//!   never sees its input end.
//! - `out`, `err`: the engine's output and error output.
//! - `pid`: the engine's process group. `exit`: its exit status, when it
//!   has quit.
//! - `seen`: touched by each connection and each line, for the idle
//!   watchdog.
//!
//! The connection (`attach`) sends `out` from a byte offset and appends
//! the lines it gets to `in`, confirming each with the new size of `in`.
//! After a dropped connection Lejce attaches again: it reads `out` from
//! where it stopped, and sends again what `in` does not have yet. Nothing
//! is lost and nothing goes twice. Every engine talks in lines of JSON, so
//! this works the same for all of them.
//!
//! An engine nobody talks to for two hours stops by itself. A folder older
//! than a day goes when the next engine starts.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// What the remote side reports on the connection's error output, in lines
/// that start with `lejce-`.
#[derive(Default, Debug)]
pub(crate) struct Markers {
    /// The engine's process group there.
    pub pid: Arc<Mutex<Option<u32>>>,
    /// The size of `in` when this connection started.
    pub size: Mutex<Option<u64>>,
    /// The size of `in` after the latest line this connection appended.
    pub confirmed: AtomicU64,
    /// The engine's exit status, once it has quit.
    pub exit: Mutex<Option<i32>>,
}

impl Markers {
    /// Markers that fill the shared slot of the engine's pid.
    pub fn new(pid: Arc<Mutex<Option<u32>>>) -> Markers {
        Markers {
            pid,
            ..Markers::default()
        }
    }

    /// Reads one line of the error output. False if it is not a marker.
    pub fn read(&self, line: &str) -> bool {
        let Some((name, value)) = line.trim().split_once(' ') else {
            return false;
        };
        match name {
            crate::host::REMOTE_PID => {
                if let Ok(pid) = value.parse() {
                    self.pid.lock().unwrap().get_or_insert(pid);
                }
            }
            "lejce-size" => *self.size.lock().unwrap() = value.parse().ok(),
            "lejce-ack" => {
                if let Ok(size) = value.parse() {
                    self.confirmed.fetch_max(size, Ordering::SeqCst);
                }
            }
            "lejce-exit" => *self.exit.lock().unwrap() = value.parse().ok(),
            _ => return false,
        }
        true
    }
}

/// The run's folder, as the remote shell sees it.
pub(crate) fn folder(id: &str) -> String {
    format!("\"$HOME/.cache/lejce/runs/{id}\"")
}

/// An engine nobody talks to for this long stops by itself, in minutes.
const IDLE_MINUTES: u32 = 120;

/// The script that runs the engine there, written to `run.sh` in the run's
/// folder. `command` is the engine's command line, quoted for the shell,
/// with `cd` into its folder first.
pub(crate) fn runner(id: &str, command: &str) -> String {
    let d = folder(id);
    format!(
        "d={d}\n\
         echo $$ > \"$d/pid\"\n\
         tail -c +1 -f \"$d/in\" > \"$d/fifo\" &\n\
         feeder=$!\n\
         (\n\
           while kill -0 $$ 2>/dev/null; do\n\
             sleep 60\n\
             [ -n \"$(find \"$d/seen\" \"$d/out\" -mmin -{IDLE_MINUTES} 2>/dev/null)\" ] || kill -TERM -$$\n\
           done\n\
         ) &\n\
         ( {command} ) < \"$d/fifo\" > \"$d/out\" 2> \"$d/err\"\n\
         echo $? > \"$d/exit\"\n\
         kill $feeder 2>/dev/null\n"
    )
}

/// The script that prepares the run's folder and starts `run.sh`, which it
/// reads on its input, detached in a process group of its own. It ends at
/// once.
pub(crate) fn start(id: &str) -> String {
    let d = folder(id);
    format!(
        "find \"$HOME/.cache/lejce/runs\" -mindepth 1 -maxdepth 1 -mtime +1 -exec rm -rf {{}} + 2>/dev/null; \
         d={d}; mkdir -p \"$d\" && cd \"$d\" && : > in && : > out && : > err && touch seen && \
         mkfifo fifo && cat > run.sh || exit 4; \
         if command -v setsid >/dev/null 2>&1; then \
           setsid sh run.sh < /dev/null > /dev/null 2>&1 & \
         else \
           perl -e 'setpgrp(0, 0); exec @ARGV' sh run.sh < /dev/null > /dev/null 2>&1 & \
         fi"
    )
}

/// The connection to a run: it reports the engine's pid and the size of
/// `in`, sends `out` from byte `offset` (counted from 0) until the engine
/// has quit, and appends each line of its input to `in`. When the engine
/// quits, it reports the exit status and the end of `err`. Exit 3: the
/// run's folder is gone.
pub(crate) fn attach(id: &str, offset: u64) -> String {
    let d = folder(id);
    format!(
        "d={d}; cd \"$d\" 2>/dev/null || exit 3; \
         i=0; while [ ! -s pid ] && [ $i -lt 50 ]; do sleep 0.1; i=$((i+1)); done; \
         printf 'lejce-pid %s\\n' \"$(cat pid)\" >&2; \
         printf 'lejce-size %s\\n' \"$(wc -c < in | tr -d ' ')\" >&2; \
         touch seen; \
         ( pos={offset}; \
           while :; do \
             [ -e pid ] || break; \
             size=$(wc -c < out | tr -d ' '); \
             if [ \"$size\" -gt \"$pos\" ]; then tail -c +$((pos+1)) out | head -c $((size-pos)); pos=$size; \
             elif [ -e exit ]; then break; \
             else sleep 0.2; fi; \
           done; \
           [ -e exit ] && printf 'lejce-exit %s\\n' \"$(cat exit)\" >&2; \
           [ -e err ] && tail -c 16384 err >&2 ) & \
         while IFS= read -r line; do \
           printf '%s\\n' \"$line\" >> in; \
           printf 'lejce-ack %s\\n' \"$(wc -c < in | tr -d ' ')\" >&2; \
           touch seen; \
         done; \
         wait"
    )
}

/// Stops the run's engine and removes its folder.
pub(crate) fn close(id: &str) -> String {
    let d = folder(id);
    format!(
        "d={d}; if [ -s \"$d/pid\" ]; then p=$(cat \"$d/pid\"); \
         kill -TERM -$p 2>/dev/null; sleep 1; kill -KILL -$p 2>/dev/null; fi; rm -rf \"$d\""
    )
}

/// Frees a forwarded port that a dropped connection still holds on the
/// remote machine: its sshd process does not know yet that the client is
/// gone. Only processes of the same user, as `ss` or `lsof` shows them.
pub(crate) fn free_port(port: u16) -> String {
    format!(
        "p=$(ss -ltnpH \"sport = :{port}\" 2>/dev/null | sed -n 's/.*pid=\\([0-9]*\\).*/\\1/p' | head -n 1); \
         [ -n \"$p\" ] || p=$(lsof -ti tcp:{port} -sTCP:LISTEN 2>/dev/null | head -n 1); \
         [ -n \"$p\" ] && kill \"$p\" 2>/dev/null; true"
    )
}

/// A new id for a run's folder.
pub(crate) fn new_id() -> String {
    crate::run::new_session_id()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    /// A temporary HOME, removed at the end of the test.
    struct Home(std::path::PathBuf);

    impl Home {
        fn new(name: &str) -> Home {
            let path =
                std::env::temp_dir().join(format!("lejce-detached-{}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Home(path)
        }

        fn path(&self) -> &std::path::Path {
            &self.0
        }
    }

    impl Drop for Home {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// The scripts run in a local shell, with HOME in a temporary folder,
    /// so that the tests need no server.
    fn shell(home: &std::path::Path, script: &str) -> Command {
        let mut command = Command::new("sh");
        command.args(["-c", script]).env("HOME", home);
        command
    }

    fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
        let started = Instant::now();
        while !done() {
            assert!(started.elapsed() < Duration::from_secs(10), "{what}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    #[test]
    fn markers() {
        let m = Markers::default();
        assert!(m.read("lejce-pid 42\n"));
        assert!(m.read("lejce-size 10"));
        assert!(m.read("lejce-ack 25"));
        assert!(m.read("lejce-ack 20"));
        assert!(m.read("lejce-exit 1"));
        assert!(!m.read("some error"));
        assert_eq!(*m.pid.lock().unwrap(), Some(42));
        assert_eq!(*m.size.lock().unwrap(), Some(10));
        assert_eq!(m.confirmed.load(Ordering::SeqCst), 25);
        assert_eq!(*m.exit.lock().unwrap(), Some(1));
    }

    /// An engine that answers each line, a connection that drops, and a
    /// second connection that reads on from where the first stopped.
    #[test]
    fn a_run_outlives_its_connection() {
        let home = Home::new("run");
        let id = "test-run";
        // The engine: echoes each line, slowly enough to be cut off.
        let engine = "while IFS= read -r l; do sleep 0.3; echo \"got $l\"; done";
        let mut start = shell(home.path(), &start(id))
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        start
            .stdin
            .take()
            .unwrap()
            .write_all(runner(id, engine).as_bytes())
            .unwrap();
        assert!(start.wait().unwrap().success());
        let dir = home.path().join(".cache/lejce/runs").join(id);

        // The first connection sends two lines, and drops before the
        // answers.
        let mut first = shell(home.path(), &attach(id, 0))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut input = first.stdin.take().unwrap();
        input.write_all(b"one\ntwo\n").unwrap();
        wait_for("two lines in `in`", || {
            std::fs::read_to_string(dir.join("in")).unwrap_or_default() == "one\ntwo\n"
        });
        let _ = first.kill();
        let _ = first.wait();

        // The engine went on: both answers are in `out`.
        wait_for("two answers", || {
            std::fs::read_to_string(dir.join("out")).unwrap_or_default() == "got one\ngot two\n"
        });

        // The second connection reads on from the first answer's end.
        let mut second = shell(home.path(), &attach(id, "got one\n".len() as u64))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let markers = Markers::default();
        let mut errors = BufReader::new(second.stderr.take().unwrap());
        let mut line = String::new();
        while markers.size.lock().unwrap().is_none() {
            line.clear();
            errors.read_line(&mut line).unwrap();
            markers.read(&line);
        }
        assert_eq!(*markers.size.lock().unwrap(), Some(8));
        let mut output = BufReader::new(second.stdout.take().unwrap());
        line.clear();
        output.read_line(&mut line).unwrap();
        assert_eq!(line, "got two\n");

        // A third line through the second connection, confirmed by size.
        let mut input = second.stdin.take().unwrap();
        input.write_all(b"three\n").unwrap();
        line.clear();
        output.read_line(&mut line).unwrap();
        assert_eq!(line, "got three\n");
        loop {
            line.clear();
            errors.read_line(&mut line).unwrap();
            markers.read(&line);
            if markers.confirmed.load(Ordering::SeqCst) == 14 {
                break;
            }
        }

        // Closing stops the engine and removes the folder.
        drop(input);
        let _ = second.kill();
        let _ = second.wait();
        assert!(shell(home.path(), &close(id)).status().unwrap().success());
        assert!(!dir.exists());
    }

    #[test]
    fn a_quitting_engine_reports_its_status_and_errors() {
        let home = Home::new("quit");
        let id = "test-quit";
        let engine = "echo answer; echo trouble >&2; exit 7";
        let mut start = shell(home.path(), &start(id))
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        start
            .stdin
            .take()
            .unwrap()
            .write_all(runner(id, engine).as_bytes())
            .unwrap();
        assert!(start.wait().unwrap().success());
        let out = shell(home.path(), &attach(id, 0))
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), "answer\n");
        let errors = String::from_utf8_lossy(&out.stderr);
        assert!(errors.contains("lejce-exit 7"), "{errors}");
        assert!(errors.contains("trouble"), "{errors}");
        let _ = shell(home.path(), &close(id)).status();
    }

    #[test]
    fn a_missing_run_exits_with_3() {
        let home = Home::new("missing");
        let status = shell(home.path(), &attach("nope", 0))
            .stdin(Stdio::null())
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(3));
    }
}
