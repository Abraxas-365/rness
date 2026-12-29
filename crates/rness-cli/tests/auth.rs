//! `rness auth` through the binary, with its credentials in a temporary
//! home. Nothing here reaches the network or opens a browser.

use std::io::Write as _;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use rness_providers::auth::{CredentialStore, Tokens};

fn rness(home: &Path, args: &[&str], input: &str) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_rness"))
        .args(args)
        .current_dir(home)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("RNESS_HOME", home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // A command that never reads its input may close it first.
    let _ = child.stdin.take().unwrap().write_all(input.as_bytes());
    child.wait_with_output().unwrap()
}

fn store(home: &Path) -> CredentialStore {
    CredentialStore::new(home.join("credentials.json"))
}

#[test]
fn logout_by_alias_removes_the_sign_in() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(dir.path());
    let tokens = Tokens {
        access_token: "at".into(),
        ..Default::default()
    };
    for entry in ["openai-chatgpt", "openai-chatgpt/work", "github-copilot"] {
        store.save_tokens(entry, &tokens).unwrap();
    }
    store.save_api_key("openai", "sk").unwrap();
    let logout = |args: &[&str]| {
        let args = [&["auth", "logout", "--provider"], args].concat();
        let output = rness(dir.path(), &args, "");
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap()
    };

    // `openai` is the API key entry, not the ChatGPT sign-in.
    assert!(logout(&["openai"]).contains("openai credentials removed"));
    assert_eq!(
        store.list().unwrap(),
        ["github-copilot", "openai-chatgpt", "openai-chatgpt/work"]
    );
    logout(&["chatgpt", "--account", "work"]);
    assert_eq!(store.list().unwrap(), ["github-copilot", "openai-chatgpt"]);
    logout(&["chatgpt"]);
    logout(&["copilot"]);
    assert!(store.list().unwrap().is_empty());
    assert!(logout(&["chatgpt"]).contains("No stored credentials for chatgpt"));
}

#[test]
fn a_wrong_code_from_a_relay_fails_with_the_reason() {
    let dir = tempfile::tempdir().unwrap();
    let output = rness(
        dir.path(),
        &["auth", "login", "--manual"],
        "abc#other\nnever-read#x\n",
    );
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(error.contains("another sign-in"), "{error}");
    assert!(store(dir.path()).list().unwrap().is_empty());
}
