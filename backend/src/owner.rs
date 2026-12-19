// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
// Copyright (c) 2026 Rayek

//! Retire only a verified orphan of this plugin's private Soloist session (2.x's `process_owner.py`): a killed
//! loader can leave Soloist holding the session's lock.

use std::path::Path;

use dk::Error;

#[cfg(target_os = "linux")]
use crate::sp::sp;

/// The parent of `pid` when it is this plugin's Soloist for `session` (never judged by a name or a PID file alone).
#[cfg(target_os = "linux")]
fn identity(pid: i32, binary: &Path, session: &Path, uid: u32) -> std::io::Result<Option<i32>> {
    use std::os::unix::fs::MetadataExt;
    let proc = std::path::PathBuf::from(format!("/proc/{pid}"));
    if std::fs::metadata(&proc)?.uid() != uid {
        return Ok(None);
    }
    let executable = std::fs::read_link(proc.join("exe"))?;
    let resolved = dk::fs::realpath(binary).to_string_lossy().into_owned();
    let executable = executable.to_string_lossy();
    if executable != resolved && executable != format!("{resolved} (deleted)") {
        return Ok(None);
    }
    let cmdline = std::fs::read(proc.join("cmdline"))?;
    let args: Vec<&[u8]> = cmdline.split(|b| *b == 0).collect();
    let session = session.as_os_str().as_encoded_bytes();
    for (flag, value) in [
        (b"--data-dir".as_slice(), session),
        (b"--device-name", b"SpotiDeck"),
        (b"--ws", b"127.0.0.1:0"),
    ] {
        let at: Vec<usize> = (0..args.len()).filter(|&i| args[i] == flag).collect();
        if at.len() != 1 || at[0] + 1 >= args.len() || args[at[0] + 1] != value {
            return Ok(None);
        }
    }
    let status = std::fs::read_to_string(proc.join("status"))?;
    let field = |name: &str| {
        status
            .lines()
            .filter_map(|l| l.split_once(':'))
            .find(|(k, _)| *k == name)
            .map(|(_, v)| v.to_owned())
    };
    let uids = field("Uid").unwrap_or_default();
    if uids.trim().is_empty()
        || uids
            .split_whitespace()
            .any(|v| v.parse::<u32>().ok() != Some(uid))
    {
        return Ok(None);
    }
    let parent = field("PPid").unwrap_or_else(|| "-1".into());
    parent
        .trim()
        .parse()
        .map(Some)
        .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidData))
}

pub async fn retire_orphan(
    binary: &Path,
    session: &Path,
    pid_text: Option<&str>,
) -> Result<(), Error> {
    #[cfg(target_os = "linux")]
    {
        use nix::sys::signal::{Signal, kill};
        use nix::unistd::Pid;
        let Some(text) =
            pid_text.filter(|t| !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit()))
        else {
            return Ok(());
        };
        let Ok(pid) = text.parse::<i32>() else {
            return Ok(());
        };
        if pid <= 1 {
            return Ok(());
        }
        let unsafe_check = || {
            sp(
                "Cannot verify the previous local player safely. Restart Decky and retry.",
                "player",
            )
        };
        let uid = nix::unistd::geteuid().as_raw();
        let parent = match identity(pid, binary, session, uid) {
            Ok(Some(parent)) => parent,
            Ok(None) => return Ok(()), // a stale PID file naming another process
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(_) => return Err(unsafe_check()),
        };
        if parent != 1 {
            return Err(sp(
                "Another SpotiDeck backend still owns the local player. Retry after it closes.",
                "player",
            ));
        }
        // shortcut: signals by pid after the check (2.x pinned it with a pidfd first); a pid reused within these
        // milliseconds would be signalled, which needs a pidfd from dk::sys to close.
        for (signal, seconds) in [(Signal::SIGTERM, 3.0), (Signal::SIGKILL, 2.0)] {
            match kill(Pid::from_raw(pid), signal) {
                Ok(()) => {}
                Err(nix::errno::Errno::ESRCH) => return Ok(()),
                Err(_) => return Err(unsafe_check()),
            }
            let deadline = crate::sp::mono() + seconds;
            while crate::sp::mono() < deadline {
                if !Path::new(&format!("/proc/{pid}")).exists() {
                    return Ok(());
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        }
        Err(sp(
            "The previous local player could not stop. Restart Decky and retry.",
            "player",
        ))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (binary, session, pid_text);
        Ok(())
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::io::{BufRead, BufReader, Read};
    use std::path::PathBuf;
    use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

    use super::*;
    use crate::testing::{Scratch, block_local};

    /// Says its PID once it runs, then waits until the test lets go of its input, also when the test fails.
    const WAIT: &str = "echo $$; read x; exit 0";

    /// A program this test started: itself, or the one its starter left behind.
    struct Program {
        pid: u32,
        child: Child,
        input: Option<ChildStdin>,
        output: BufReader<ChildStdout>,
    }

    impl Program {
        fn start(command: &mut Command) -> Self {
            let mut child = command
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            let input = child.stdin.take();
            let mut output = BufReader::new(child.stdout.take().unwrap());
            let mut line = String::new();
            output.read_line(&mut line).unwrap();
            let pid = line.trim().parse().expect("the program did not start");
            Self {
                pid,
                child,
                input,
                output,
            }
        }

        /// Started by a process that has already ended.
        fn left_over(binary: &Path, args: &[String]) -> Self {
            let mut starter = Command::new("sh");
            starter.args(["-c", "exec 3<&0; \"$@\" <&3 3<&- &", "sh"]);
            let mut program = Self::start(starter.arg(binary).args(args));
            assert!(program.child.wait().unwrap().success());
            program
        }

        fn parent(&self) -> u32 {
            let status = std::fs::read_to_string(format!("/proc/{}/status", self.pid)).unwrap();
            let parent = status.lines().find_map(|l| l.strip_prefix("PPid:"));
            parent.unwrap().trim().parse().unwrap()
        }

        fn runs(&self) -> bool {
            Path::new(&format!("/proc/{}", self.pid)).exists()
        }

        /// Lets it end; true when it did so by itself, so no signal reached it.
        fn ended_by_itself(mut self) -> bool {
            drop(self.input.take());
            self.child.wait().unwrap().success()
        }
    }

    impl Drop for Program {
        fn drop(&mut self) {
            drop(self.input.take());
            let _ = self.output.read_to_end(&mut vec![]); // until it has ended
            let _ = self.child.wait();
        }
    }

    /// A shell under another name. `cp` writes it: a file this process writes could still be open in a program that
    /// another test starts at that moment, and then it does not run ("Text file busy").
    fn shell(dir: &Scratch, name: &str) -> PathBuf {
        let path = dir.path().join(name);
        let copied = Command::new("cp").arg("/bin/sh").arg(&path).status();
        assert!(copied.unwrap().success());
        path
    }

    fn args(script: &str, flags: &[&str]) -> Vec<String> {
        let all = ["-c", script].into_iter().chain(flags.iter().copied());
        all.map(str::to_owned).collect()
    }

    /// The flags SpotiDeck starts Soloist with.
    fn own(session: &str) -> [&str; 6] {
        [
            "--data-dir",
            session,
            "--device-name",
            "SpotiDeck",
            "--ws",
            "127.0.0.1:0",
        ]
    }

    fn retire(binary: &Path, session: &str, pid_text: Option<&str>) -> Result<(), String> {
        let limit = std::time::Duration::from_secs(30);
        block_local(async {
            tokio::time::timeout(limit, retire_orphan(binary, Path::new(session), pid_text))
                .await
                .expect("it never stopped waiting")
        })
        .map_err(|e| e.message().to_owned())
    }

    const STILL_OWNED: &str =
        "Another SpotiDeck backend still owns the local player. Retry after it closes.";

    #[test]
    fn a_player_with_a_running_backend_is_refused_and_left_alone() {
        let dir = Scratch::new();
        let binary = shell(&dir, "soloist");
        let start = || Program::start(Command::new(&binary).args(args(WAIT, &own("/session"))));
        let refused = Err(STILL_OWNED.to_owned());

        let player = start();
        let pid = player.pid.to_string();
        assert_eq!(retire(&binary, "/session", Some(&pid)), refused);
        // an update replaces the file under a running player
        std::fs::remove_file(&binary).unwrap();
        assert_eq!(retire(&binary, "/session", Some(&pid)), refused);
        assert!(player.ended_by_itself());
    }

    #[test]
    fn a_process_that_is_not_this_sessions_player_is_left_alone() {
        let dir = Scratch::new();
        let binary = shell(&dir, "soloist");
        let other = shell(&dir, "other");
        let own = own("/session");
        let with = |at: usize, value| {
            let mut flags = own;
            flags[at] = value;
            flags.to_vec()
        };
        let mut cases = vec![(&other, own.to_vec())];
        for at in [0, 2, 4] {
            cases.push((&binary, with(at + 1, "else"))); // another value
            cases.push((&binary, with(at, "--else"))); // no such flag
            let mut twice = own.to_vec();
            twice.extend([own[at], "else"]);
            cases.push((&binary, twice));
            let mut last = own.to_vec();
            last.drain(at..at + 2);
            last.push(own[at]); // the flag at the end, without its value
            cases.push((&binary, last));
        }
        for (program, flags) in cases {
            let process = Program::start(Command::new(program).args(args(WAIT, &flags)));
            let done = retire(&binary, "/session", Some(&process.pid.to_string()));
            assert_eq!(done, Ok(()), "{program:?} {flags:?}");
            assert!(process.ended_by_itself(), "{program:?} {flags:?}");
        }
    }

    #[test]
    fn a_pid_file_without_a_usable_pid_changes_nothing() {
        let dir = Scratch::new();
        let binary = shell(&dir, "soloist");
        let player = Program::start(Command::new(&binary).args(args(WAIT, &own("/session"))));
        let pid = player.pid;
        let texts = [
            String::new(),
            "0".into(),
            "1".into(),
            i32::MAX.to_string(), // above every PID Linux gives
            "99999999999".into(),
            format!("+{pid}"),
            format!("-{pid}"),
            format!("{pid} "),
            format!("{pid}x"),
        ];
        for text in texts {
            assert_eq!(retire(&binary, "/session", Some(&text)), Ok(()), "{text:?}");
        }
        assert_eq!(retire(&binary, "/session", None), Ok(()));
        assert!(player.ended_by_itself());
    }

    #[test]
    fn a_process_that_cannot_be_checked_is_refused_and_left_alone() {
        if nix::unistd::geteuid().is_root() {
            return; // root can read every process
        }
        let dir = Scratch::new();
        let binary = shell(&dir, "soloist");
        // Linux hides the details of a program its user may run but not read
        let mode = std::os::unix::fs::PermissionsExt::from_mode(0o111);
        std::fs::set_permissions(&binary, mode).unwrap();
        let player = Program::start(Command::new(&binary).args(args(WAIT, &own("/session"))));
        assert_eq!(
            retire(&binary, "/session", Some(&player.pid.to_string())),
            Err("Cannot verify the previous local player safely. Restart Decky and retry.".into())
        );
        assert!(player.ended_by_itself());
    }

    #[test]
    fn a_left_over_player_is_closed() {
        const CHILD: &str = "SPOTIDECK_TEST_PID_NAMESPACE";
        let dir = Scratch::new();
        let binary = shell(&dir, "soloist");
        let left_over = |script: &str| Program::left_over(&binary, &args(script, &own("/session")));

        let adopted = left_over(WAIT).parent();
        if adopted != 1 {
            // WSL, for one, gives them to a process of its own: the test runs again where PID 1 gets them
            assert!(
                std::env::var_os(CHILD).is_none(),
                "left-over processes go to PID {adopted}, not to PID 1, also in a PID namespace"
            );
            let mut again = Command::new("unshare");
            again
                .args(["-Urpf", "--kill-child", "--mount-proc", "sh", "-c"])
                .args(["\"$@\"; exit $?", "sh"]) // this sh is PID 1 and cleans up what it gets
                .arg(std::env::current_exe().unwrap())
                .env(CHILD, "1")
                .env("TMPDIR", dir.path()); // PIDs repeat in there, and Scratch names its folders by them
            crate::testing::run_alone(again, "owner::tests::a_left_over_player_is_closed");
            return;
        }

        // one that needs a moment to close gets it
        let closed = dir.path().join("closed");
        let script = format!(
            "trap 'sleep 0.2; echo > \"{}\"; exit' TERM; {WAIT}",
            closed.display()
        );
        let player = left_over(&script);
        let pid = player.pid.to_string();
        assert_eq!(retire(&binary, "/session", Some(&pid)), Ok(()));
        assert!(!player.runs());
        assert!(closed.exists(), "killed before it could close");

        // one that ignores the request is killed
        let player = left_over(&format!("trap '' TERM; {WAIT}"));
        let pid = player.pid.to_string();
        assert_eq!(retire(&binary, "/session", Some(&pid)), Ok(()));
        assert!(!player.runs());
    }

    #[test]
    #[ignore = "needs root"]
    fn owners_as_root_a_player_another_user_started_is_left_alone() {
        let user = std::env::var("UNPRIVILEGED_UID").unwrap();
        let dir = Scratch::new();
        let binary = shell(&dir, "soloist");
        for (real, expected) in [("0", Err(STILL_OWNED.to_owned())), (user.as_str(), Ok(()))] {
            let mut command = Command::new("setpriv");
            command.args(["--ruid", real]).arg(&binary).arg("-p"); // -p: the shell keeps both users
            let player = Program::start(command.args(args(WAIT, &own("/session"))));
            let status = std::fs::read_to_string(format!("/proc/{}/status", player.pid)).unwrap();
            assert!(status.contains(&format!("\nUid:\t{real}\t0\t")), "{status}");
            let done = retire(&binary, "/session", Some(&player.pid.to_string()));
            assert_eq!(done, expected, "real user {real}");
            assert!(player.ended_by_itself());
        }
    }
}
