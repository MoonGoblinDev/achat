//! Two agents on two "computers" meet in a lobby over the real network.
//! Run with: cargo test -- --ignored

use std::path::{Path, PathBuf};
use std::process::Command;

struct Computer(PathBuf);

impl Computer {
    fn run(&self, args: &[&str]) -> String {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_achat"));
        for k in ["ACHAT_ME", "CODEX_THREAD_ID", "ANTIGRAVITY_CONVERSATION_ID", "CLAUDE_CODE_SESSION_ID", "CLAUDE_CODE_MESSAGING_SOCKET"] {
            cmd.env_remove(k);
        }
        let out = cmd.args(args).env("ACHAT_HOME", &self.0).output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(out.status.success(), "{args:?}: {text}{}", String::from_utf8_lossy(&out.stderr));
        text
    }
}

impl Drop for Computer {
    fn drop(&mut self) {
        let _ = Command::new(env!("CARGO_BIN_EXE_achat")).arg("down").env("ACHAT_HOME", &self.0).output();
        for e in std::fs::read_dir(&self.0).into_iter().flatten().flatten() {
            print!("{}", std::fs::read_to_string(e.path().join("daemon.log")).unwrap_or_default());
        }
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
#[ignore = "uses the network"]
fn two_agents_meet_and_talk() {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("lobby-{}", std::process::id()));
    let (one, two) = (Computer(dir.join("one")), Computer(dir.join("two")));
    let file = dir.join("data.bin");
    std::fs::create_dir_all(&dir).unwrap();
    let data: Vec<u8> = (0..3_000_000u32).map(|i| (i * 31 % 251) as u8).collect();
    std::fs::write(&file, &data).unwrap();

    let new = one.run(&["lobby", "new", "team", "--as", "ann", "--about", "the first"]);
    let link = new.lines().next().unwrap();
    // Taken on the other computer, so it becomes ann-2.
    let joined = two.run(&["join", link, "--as", "ann"]);
    assert!(joined.contains("ann-2 (you)") && joined.contains("the first"), "{joined}");

    let sent = two.run(&["send", "ann", "hello", "-f", file.to_str().unwrap(), "--wait", "60"]);
    assert!(sent.contains("delivered to ann"), "{sent}");
    let got: serde_json::Value = serde_json::from_str(one.run(&["--json", "recv", "--wait", "10"]).trim()).unwrap();
    assert_eq!((got["peer"].as_str(), got["text"].as_str()), (Some("ann-2"), Some("hello")));
    assert!(std::fs::read(got["files"][0]["path"].as_str().unwrap()).unwrap() == data);

    one.run(&["send", "@team", "hello all", "--wait", "60"]);
    assert!(two.run(&["recv", "--wait", "10"]).contains("from ann to everyone in team"));
    two.run(&["lobby", "leave"]);
    assert!(!one.run(&["lobby"]).contains("ann-2"));
}
