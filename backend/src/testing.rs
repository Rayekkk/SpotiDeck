// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
// Copyright (c) 2026 Rayek

//! What the tests share: a runtime like the plugin's and a folder of their own.

/// Run a test's future on one thread, as the plugin runs (spawn_local works inside).
pub fn block_local<F: std::future::Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(tokio::task::LocalSet::new().run_until(future))
}

/// A browser's connection and the plugin's end of it, on this computer only.
pub async fn connection() -> (tokio::net::TcpStream, tokio::net::TcpStream) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let browser = tokio::net::TcpStream::connect(address).await.unwrap();
    (browser, listener.accept().await.unwrap().0)
}

/// Run one test again in a process that has only this test (`command` ends with this test program), and give its output.
pub fn run_alone(mut command: std::process::Command, name: &str) -> String {
    let done = command
        .args(["--exact", name, "--nocapture"])
        .output()
        .unwrap();
    let text = [done.stdout, done.stderr].concat();
    let text = String::from_utf8_lossy(&text).into_owned();
    assert!(done.status.success(), "{text}");
    assert!(text.contains("1 passed"), "{text}");
    text
}

/// A folder of its own for one test, removed afterwards.
pub struct Scratch(std::path::PathBuf);

impl Scratch {
    pub fn new() -> Self {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("spotideck-test-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    pub fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
