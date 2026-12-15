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
