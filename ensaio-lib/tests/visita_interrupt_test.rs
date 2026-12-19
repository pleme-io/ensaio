use std::process::Command;
use std::time::{Duration, Instant};

use ensaio::visita::interrupt::{Interrupt, SIGINT, SIGTERM};

const CHILD: &str = "VISITA_INTERRUPT_CHILD";

fn send(signal: &str) {
    let ok = Command::new("kill")
        .args([signal, &std::process::id().to_string()])
        .status()
        .unwrap()
        .success();
    assert!(ok, "kill {signal} failed");
}

fn seen(i: &Interrupt, want: i32) -> bool {
    let end = Instant::now() + Duration::from_secs(10);
    while Instant::now() < end {
        if i.signal() == Some(want) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    false
}

#[test]
#[ignore = "run only as the child of an_inherited_ignored_sigint_still_reaches_the_run"]
fn child_installs_and_catches() {
    if std::env::var_os(CHILD).is_none() {
        return;
    }
    send("-INT");
    std::thread::sleep(Duration::from_millis(200));
    let i = Interrupt::install().unwrap();
    assert_eq!(i.signal(), None);
    send("-INT");
    assert!(seen(&i, SIGINT), "SIGINT never reached the handler");
    let j = Interrupt::install().unwrap();
    send("-TERM");
    assert!(seen(&j, SIGTERM), "SIGTERM never reached the handler");
    assert!(i.reason().unwrap().contains("interrupted by SIGINT"));
}

#[test]
fn an_inherited_ignored_sigint_still_reaches_the_run() {
    let me = std::env::current_exe().unwrap();
    let out = Command::new("sh")
        .arg("-c")
        .arg(r#"trap '' INT; exec "$0" --exact child_installs_and_catches --ignored --nocapture --test-threads 1"#)
        .arg(&me)
        .env(CHILD, "1")
        .output()
        .unwrap();
    let text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success(), "{:?}\n{text}", out.status);
    assert!(text.contains("1 passed"), "{text}");
}

#[test]
fn a_trip_keeps_the_first_signal_and_names_it() {
    let i = Interrupt::new();
    assert!(i.reason().is_none());
    i.trip(SIGTERM);
    i.trip(SIGINT);
    assert_eq!(i.signal(), Some(SIGTERM));
    assert!(i.reason().unwrap().contains("SIGTERM"));
    assert_eq!(ensaio::visita::interrupt::exit_code(SIGTERM), 143);
}
