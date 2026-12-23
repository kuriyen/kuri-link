//! The gateway program: its commands issue tickets, show what is paired and
//! registered, and unpair, while it forwards a phone's requests to a back end
//! behind it.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use kuri_link::{
    CallError, Error, FaultCode, Methods, Node, NodeKey, PeerAddr, Registration, RelayUrl, Relays,
    StreamError, Ticket, Value, STREAM_DENIED,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const PROGRAM: &str = env!("CARGO_BIN_EXE_kuri-link-gateway");

/// Stops the gateway however the test ends.
struct Gateway(Child);

impl Drop for Gateway {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Gateway {
    /// Stops the gateway as a supervisor does, and waits until it has.
    fn stop(mut self) {
        let terminated = Command::new("kill")
            .args(["-TERM", &self.0.id().to_string()])
            .status()
            .expect("kill runs");
        assert!(terminated.success());
        assert!(
            self.0.wait().unwrap().success(),
            "the gateway stops cleanly"
        );
    }
}

/// Starts the gateway on `dir` and reads the line it prints once it serves.
fn start(dir: &Path) -> (Gateway, String) {
    start_with(dir, &[])
}

/// Starts the gateway on `dir` with the options `args`.
fn start_with(dir: &Path, args: &[&str]) -> (Gateway, String) {
    let mut gateway = Gateway(
        Command::new(PROGRAM)
            .arg("--dir")
            .arg(dir)
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("the gateway starts"),
    );
    let mut line = String::new();
    BufReader::new(gateway.0.stdout.take().unwrap())
        .read_line(&mut line)
        .expect("the gateway says it serves");
    (gateway, line.trim().to_owned())
}

/// Runs a command against the gateway on `dir`: its output, or its error.
fn command(dir: &Path, args: &[&str]) -> Result<String, String> {
    let out = Command::new(PROGRAM)
        .arg("--dir")
        .arg(dir)
        .args(args)
        .stderr(Stdio::piped())
        .output()
        .expect("the command runs");
    if out.status.success() {
        Ok(String::from_utf8(out.stdout).unwrap())
    } else {
        Err(String::from_utf8(out.stderr).unwrap())
    }
}

fn ticket(dir: &Path, who: &str) -> Ticket {
    let all: &[&str] = if who == "back-end" {
        &[]
    } else {
        &["--all-apps"]
    };
    command(dir, &[&["pair", who], all].concat())
        .expect("a ticket")
        .trim()
        .parse()
        .expect("the ticket reads")
}

/// Asks the gateway's access check at `at`, with `method`, whether the relay
/// may carry `key`, as `iroh-relay` asks. Returns the status and the text.
fn relay_check(at: &str, method: &str, key: Option<&str>) -> (u16, String) {
    let mut stream = std::net::TcpStream::connect(at).expect("the check listens");
    let key = key.map(|key| format!("X-Iroh-NodeId: {key}\r\n"));
    write!(
        stream,
        "{method} / HTTP/1.1\r\nHost: {at}\r\n{}Content-Length: 0\r\nConnection: close\r\n\r\n",
        key.unwrap_or_default()
    )
    .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    let (head, text) = response.split_once("\r\n\r\n").expect("an HTTP response");
    let status = head.split(' ').nth(1).unwrap().parse().unwrap();
    (status, text.to_owned())
}

fn carries(at: &str, key: &str) -> bool {
    match relay_check(at, "POST", Some(key)) {
        (200, text) => text == "true",
        other => panic!("{other:?}"),
    }
}

/// A fresh directory under the system's temporary one, removed on drop.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Scratch {
        let name = format!("kuri-link-{}", NodeKey::generate().public().fmt_short());
        Scratch(std::env::temp_dir().join(name))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_gateway_pairs_both_sides_and_forwards_between_them() {
    let dir = Scratch::new();
    let (gateway, ready) = start(&dir.0);

    let back_end_ticket = ticket(&dir.0, "back-end");
    let back_end = Node::builder()
        .relays(Relays::None)
        .serve(
            "echo",
            Methods::new()
                .typed("whoami", |caller, (): ()| async move {
                    Ok(caller.peer().map(|p| p.to_string()))
                })
                // Has one thing to say, and stays for as long as it may.
                .duplex("follow", |_caller, _args, mut io| async move {
                    let _ = io.send.write_all(b"!").await;
                    io.send.closed().await;
                    Ok(())
                }),
        )
        .behind_gateway(back_end_ticket.addr.clone())
        .bind()
        .await
        .unwrap();
    back_end
        .pair_gateway(&back_end_ticket)
        .await
        .expect("pairs");
    let mut registration = back_end.registration().unwrap();
    tokio::time::timeout(
        Duration::from_secs(10),
        registration.wait_for(|r| *r == Registration::Registered),
    )
    .await
    .expect("registers in time")
    .unwrap();

    let phone = Node::builder().relays(Relays::None).bind().await.unwrap();
    let gateway_addr = phone
        .pair(&ticket(&dir.0, "phone"))
        .await
        .expect("the phone pairs");
    assert!(ready.starts_with(&format!("gateway {} on port ", gateway_addr.id)));
    let echo = phone.connect(gateway_addr.clone(), "echo").await.unwrap();
    let caller: Option<String> = echo.call_typed("whoami", &()).await.unwrap();
    assert_eq!(caller, Some(phone.id().to_string()));

    let status = command(&dir.0, &["status"]).unwrap();
    assert!(
        status.contains(&format!("echo served by {}", back_end.id())),
        "{status}"
    );
    assert!(
        status.contains(&format!("phones (1):\n  {}", phone.id())),
        "{status}"
    );

    let mut following = echo.open("follow", Value::Null).await.unwrap();
    assert_eq!(following.recv.read_u8().await.unwrap(), b'!');
    let unpaired = command(&dir.0, &["unpair", &phone.id().to_string()]).unwrap();
    assert!(unpaired.contains("unpaired the phone"), "{unpaired}");
    let ended = tokio::time::timeout(Duration::from_secs(10), following.recv.read_u8());
    let e = ended.await.expect("the stream ends").unwrap_err();
    assert_eq!(StreamError::of(&e), Some(StreamError::Reset(STREAM_DENIED)));
    let e = echo.call("whoami", Value::Null).await.unwrap_err();
    assert!(
        matches!(&e, CallError::Fault(f) if f.code == FaultCode::Denied),
        "{e}"
    );
    assert!(command(&dir.0, &["unpair", &phone.id().to_string()]).is_err());

    // One gateway to a directory.
    let second = Command::new(PROGRAM)
        .arg("--dir")
        .arg(&dir.0)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    assert!(
        String::from_utf8_lossy(&second.stderr).contains("already runs"),
        "{second:?}"
    );

    // Stopped, it says goodbye to the back end, which hears it at once.
    gateway.stop();
    assert!(!dir.0.join("control").exists());
    tokio::time::timeout(
        Duration::from_secs(5),
        registration.wait_for(|r| *r != Registration::Registered),
    )
    .await
    .expect("the back end notices the gateway left")
    .unwrap();

    // Restarted, it keeps its key and port, and the back end comes back.
    let (_gateway, again) = start(&dir.0);
    assert_eq!(again, ready);
    tokio::time::timeout(
        Duration::from_secs(40),
        registration.wait_for(|r| *r == Registration::Registered),
    )
    .await
    .expect("registers again in time")
    .unwrap();
    let status = command(&dir.0, &["status"]).unwrap();
    assert!(
        status.contains(&format!("echo served by {}", back_end.id())),
        "{status}"
    );
    assert!(status.contains("phones (0):"), "{status}");
    assert!(
        status.contains(&format!("back ends (1):\n  {}", back_end.id())),
        "{status}"
    );

    phone.shutdown().await;
    back_end.shutdown().await;
}

/// A phone paired with `--app` may use what it names and nothing else, and
/// keeps that scope across a restart of the gateway.
#[tokio::test(flavor = "multi_thread")]
async fn a_phone_paired_with_app_may_use_only_what_it_names() {
    let dir = Scratch::new();
    let (gateway, _) = start(&dir.0);

    assert!(command(&dir.0, &["pair", "back-end", "--app", "echo"]).is_err());
    assert!(command(&dir.0, &["pair", "back-end", "--all-apps"]).is_err());
    assert!(command(&dir.0, &["pair", "phone", "--app", "echo/"]).is_err());
    // Nothing is granted without being named: no default of every app.
    for who in ["phone", "browser"] {
        let e = command(&dir.0, &["pair", who]).unwrap_err();
        assert!(e.contains("--all-apps"), "{e}");
        let e = command(&dir.0, &["pair", who, "--person", "ana"]).unwrap_err();
        assert!(e.contains("--all-apps"), "{e}");
        assert!(command(&dir.0, &["pair", who, "--app", "echo", "--all-apps"]).is_err());
    }
    assert!(command(&dir.0, &["status", "--app", "echo"]).is_err());

    let back_end_ticket = ticket(&dir.0, "back-end");
    let back_end = Node::builder()
        .relays(Relays::None)
        .serve(
            "echo",
            Methods::new()
                .typed("read", |_, (): ()| async move { Ok(1u8) })
                .typed("write", |_, (): ()| async move { Ok(2u8) }),
        )
        .serve(
            "build",
            Methods::new().typed("chat", |_, (): ()| async move { Ok(3u8) }),
        )
        .behind_gateway(back_end_ticket.addr.clone())
        .bind()
        .await
        .unwrap();
    back_end
        .pair_gateway(&back_end_ticket)
        .await
        .expect("pairs");
    let mut registration = back_end.registration().unwrap();
    tokio::time::timeout(
        Duration::from_secs(10),
        registration.wait_for(|r| *r == Registration::Registered),
    )
    .await
    .expect("registers in time")
    .unwrap();

    let narrow: Ticket = command(&dir.0, &["pair", "phone", "--app", "echo/read"])
        .expect("a ticket")
        .trim()
        .parse()
        .unwrap();
    let phone = Node::builder().relays(Relays::None).bind().await.unwrap();
    let gateway_addr = phone.pair(&narrow).await.expect("the phone pairs");
    let denied = |e: CallError| matches!(&e, CallError::Fault(f) if f.code == FaultCode::Denied);

    let echo = phone.connect(gateway_addr.clone(), "echo").await.unwrap();
    let read: u8 = echo.call_typed("read", &()).await.unwrap();
    assert_eq!(read, 1);
    let e = echo.call_typed::<(), u8>("write", &()).await.unwrap_err();
    assert!(denied(e), "write is outside the scope");
    let build = phone.connect(gateway_addr.clone(), "build").await.unwrap();
    let e = build.call_typed::<(), u8>("chat", &()).await.unwrap_err();
    assert!(denied(e), "build is outside the scope");

    let status = command(&dir.0, &["status"]).unwrap();
    assert!(
        status.contains(&format!(
            "{} no one's preview, may use only echo/read",
            phone.id()
        )),
        "{status}"
    );

    // A second phone, paired without --app, may use everything.
    let wide = Node::builder().relays(Relays::None).bind().await.unwrap();
    wide.pair(&ticket(&dir.0, "phone")).await.expect("pairs");
    let build = wide.connect(gateway_addr.clone(), "build").await.unwrap();
    let chat: u8 = build.call_typed("chat", &()).await.unwrap();
    assert_eq!(chat, 3);

    // The scope is kept across a restart.
    gateway.stop();
    let (_gateway, _) = start(&dir.0);
    let status = command(&dir.0, &["status"]).unwrap();
    assert!(
        status.contains(&format!(
            "{} no one's preview, may use only echo/read",
            phone.id()
        )),
        "{status}"
    );
    assert!(
        status.contains(&format!("{} no one's preview, may use all apps", wide.id())),
        "{status}"
    );

    phone.shutdown().await;
    wide.shutdown().await;
    back_end.shutdown().await;
}

/// A phone paired with `--person` is that person to the back end, in the
/// gateway's claims, and stays theirs across a restart.
#[tokio::test(flavor = "multi_thread")]
async fn a_phone_paired_with_person_is_theirs_to_the_back_end() {
    let dir = Scratch::new();
    let (gateway, _) = start(&dir.0);

    assert!(command(&dir.0, &["pair", "back-end", "--person", "ana"]).is_err());
    assert!(command(&dir.0, &["status", "--person", "ana"]).is_err());
    assert!(command(&dir.0, &["pair", "phone", "--person", "Ana"]).is_err());
    let twice = ["pair", "phone", "--person", "ana", "--person", "bo"];
    assert!(command(&dir.0, &twice).is_err());

    let back_end_ticket = ticket(&dir.0, "back-end");
    let back_end = Node::builder()
        .relays(Relays::None)
        .serve(
            "echo",
            Methods::new().typed("whose", |caller, (): ()| async move {
                Ok(caller.person().map(|p| p.to_string()))
            }),
        )
        .behind_gateway(back_end_ticket.addr.clone())
        .bind()
        .await
        .unwrap();
    back_end
        .pair_gateway(&back_end_ticket)
        .await
        .expect("pairs");
    let mut registration = back_end.registration().unwrap();
    tokio::time::timeout(
        Duration::from_secs(10),
        registration.wait_for(|r| *r == Registration::Registered),
    )
    .await
    .expect("registers in time")
    .unwrap();

    let hers: Ticket = command(
        &dir.0,
        &["pair", "phone", "--app", "echo", "--person", "ana"],
    )
    .expect("a ticket")
    .trim()
    .parse()
    .unwrap();
    let phone = Node::builder().relays(Relays::None).bind().await.unwrap();
    let gateway_addr = phone.pair(&hers).await.expect("the phone pairs");
    let echo = phone.connect(gateway_addr.clone(), "echo").await.unwrap();
    let whose: Option<String> = echo.call_typed("whose", &()).await.unwrap();
    assert_eq!(whose.as_deref(), Some("ana"));

    // A browser's ticket, redeemed through its temporary key, too.
    let his: Ticket = command(&dir.0, &["pair", "browser", "--all-apps", "--person", "bo"])
        .expect("a ticket")
        .trim()
        .parse()
        .unwrap();
    let browser = Node::builder().relays(Relays::None).bind().await.unwrap();
    browser.pair(&his).await.expect("the browser pairs");
    let echo = browser.connect(gateway_addr.clone(), "echo").await.unwrap();
    let whose: Option<String> = echo.call_typed("whose", &()).await.unwrap();
    assert_eq!(whose.as_deref(), Some("bo"));

    let line = format!("{} ana's preview, may use only echo", phone.id());
    let his_line = format!("{} bo's preview, may use all apps", browser.id());
    let status = command(&dir.0, &["status"]).unwrap();
    assert!(
        status.contains(&line) && status.contains(&his_line),
        "{status}"
    );
    gateway.stop();
    let (_gateway, _) = start(&dir.0);
    let status = command(&dir.0, &["status"]).unwrap();
    assert!(status.contains(&line), "{status}");

    phone.shutdown().await;
    browser.shutdown().await;
    back_end.shutdown().await;
}

/// An agent paired with `pair agent` says to the back end what it is and whom
/// it acts for, and is refused once the household no longer holds them.
#[tokio::test(flavor = "multi_thread")]
async fn an_agent_paired_by_command_reaches_the_back_end_as_one() {
    let dir = Scratch::new();
    let (_gateway, _) = start(&dir.0);
    let agent = [
        "pair", "agent", "tinker", "--person", "ana", "--app", "echo",
    ];

    let e = command(&dir.0, &["--help"]).unwrap_or_else(|e| e);
    assert!(e.contains("pair agent NAME --person WHO"), "{e}");
    let e = command(&dir.0, &agent).unwrap_err();
    assert!(e.contains("not in the household"), "{e}");
    assert!(command(&dir.0, &["pair", "agent", "tinker", "--app", "echo"]).is_err());
    command(&dir.0, &["household", "set", "1", "ana=owner"]).unwrap();

    let back_end_ticket = ticket(&dir.0, "back-end");
    let back_end = Node::builder()
        .relays(Relays::None)
        .serve(
            "echo",
            Methods::new().typed("agent", |caller, (): ()| async move {
                Ok((
                    caller.person().map(|p| p.to_string()),
                    caller
                        .agent()
                        .map(|a| (a.name.to_string(), a.acts_for.to_string())),
                ))
            }),
        )
        .behind_gateway(back_end_ticket.addr.clone())
        .bind()
        .await
        .unwrap();
    back_end
        .pair_gateway(&back_end_ticket)
        .await
        .expect("pairs");
    let mut registration = back_end.registration().unwrap();
    tokio::time::timeout(
        Duration::from_secs(10),
        registration.wait_for(|r| *r == Registration::Registered),
    )
    .await
    .expect("registers in time")
    .unwrap();

    // What it says of the ticket names whom the ticket is for.
    let out = Command::new(PROGRAM)
        .arg("--dir")
        .arg(&dir.0)
        .args(agent)
        .output()
        .unwrap();
    let said = String::from_utf8(out.stderr).unwrap();
    assert!(said.contains("pairs one agent with the gateway"), "{said}");
    let its: Ticket = String::from_utf8(out.stdout)
        .unwrap()
        .trim()
        .parse()
        .expect("the ticket reads");

    let tinker = Node::builder().relays(Relays::None).bind().await.unwrap();
    let gateway_addr = tinker.pair(&its).await.expect("the agent pairs");
    let echo = tinker.connect(gateway_addr, "echo").await.unwrap();
    type Said = (Option<String>, Option<(String, String)>);
    let said: Said = echo.call_typed("agent", &()).await.unwrap();
    assert_eq!(said, (None, Some(("tinker".into(), "ana".into()))));
    let status = command(&dir.0, &["status"]).unwrap();
    let line = format!("{} ana's agent tinker, may use only echo", tinker.id());
    assert!(status.contains(&line), "{status}");

    // A household that leaves her out, and does not say she was removed.
    command(&dir.0, &["household", "set", "2", "bo=owner"]).unwrap();
    assert!(echo.call_typed::<_, Said>("agent", &()).await.is_err());

    tinker.shutdown().await;
    back_end.shutdown().await;
}

/// A phone paired with `--role` says its role to the back end, a service's
/// client paired with `pair service` says the service, and each stays what
/// it was paired as across a restart.
#[tokio::test(flavor = "multi_thread")]
async fn roles_and_services_reach_the_back_end() {
    let dir = Scratch::new();
    let (gateway, _) = start(&dir.0);

    let refused: [&[&str]; 11] = [
        &["pair", "phone", "--app", "echo", "--role", "owner"],
        &["pair", "phone", "--app", "echo", "--role", "service"],
        &[
            "pair", "phone", "--app", "echo", "--role", "app", "--role", "page",
        ],
        &["pair", "back-end", "--role", "app"],
        &["pair", "service", "Setup", "--app", "echo"],
        &["pair", "service", "setup"],
        &[
            "pair", "service", "setup", "--app", "echo", "--person", "ana",
        ],
        // A setup page's ticket names the page's origin; nothing else that
        // is not a web page has one.
        &["pair", "browser", "--app", "echo", "--role", "setup"],
        &[
            "pair",
            "phone",
            "--app",
            "echo",
            "--origin",
            "https://a.example",
        ],
        &[
            "pair",
            "browser",
            "--app",
            "echo",
            "--role",
            "app",
            "--origin",
            "https://a.example",
        ],
        &[
            "pair",
            "service",
            "setup",
            "--app",
            "echo",
            "--origin",
            "https://a.example",
        ],
    ];
    for args in refused {
        assert!(command(&dir.0, args).is_err(), "{args:?}");
    }
    assert!(command(
        &dir.0,
        &["pair", "service", "setup", "--app", "echo", "--role", "app"]
    )
    .is_err());

    let back_end_ticket = ticket(&dir.0, "back-end");
    let back_end = Node::builder()
        .relays(Relays::None)
        .serve(
            "echo",
            Methods::new().typed("what", |caller, (): ()| async move {
                Ok((
                    caller.person().map(|p| p.to_string()),
                    caller.role().map(|r| r.to_string()),
                    caller.service().map(|s| s.to_string()),
                ))
            }),
        )
        .behind_gateway(back_end_ticket.addr.clone())
        .bind()
        .await
        .unwrap();
    back_end
        .pair_gateway(&back_end_ticket)
        .await
        .expect("pairs");
    let mut registration = back_end.registration().unwrap();
    tokio::time::timeout(
        Duration::from_secs(10),
        registration.wait_for(|r| *r == Registration::Registered),
    )
    .await
    .expect("registers in time")
    .unwrap();

    type What = (Option<String>, Option<String>, Option<String>);
    let some = |s: &str| Some(s.to_owned());
    let paired = |args: &[&str]| -> Ticket {
        command(&dir.0, args)
            .expect("a ticket")
            .trim()
            .parse()
            .unwrap()
    };

    let hers = paired(&[
        "pair", "phone", "--app", "echo", "--person", "ana", "--role", "app",
    ]);
    let phone = Node::builder().relays(Relays::None).bind().await.unwrap();
    let gateway_addr = phone.pair(&hers).await.expect("the phone pairs");
    let echo = phone.connect(gateway_addr.clone(), "echo").await.unwrap();
    let what: What = echo.call_typed("what", &()).await.unwrap();
    assert_eq!(what, (some("ana"), some("app"), None));

    let setup_ticket = paired(&["pair", "service", "setup", "--app", "echo"]);
    let setup = Node::builder().relays(Relays::None).bind().await.unwrap();
    setup
        .pair(&setup_ticket)
        .await
        .expect("setup's client pairs");
    let echo = setup.connect(gateway_addr.clone(), "echo").await.unwrap();
    let what: What = echo.call_typed("what", &()).await.unwrap();
    assert_eq!(what, (None, None, some("setup")));

    // Her phone, offered another role, keeps its own.
    let page = paired(&[
        "pair", "phone", "--app", "echo", "--person", "ana", "--role", "page",
    ]);
    phone
        .pair(&page)
        .await
        .expect_err("a device's role never changes");

    // A browser's ticket carries its role through the temporary key, and
    // refuses another role the same way.
    let setup_page = paired(&[
        "pair",
        "browser",
        "--app",
        "echo",
        "--person",
        "ana",
        "--role",
        "setup",
        "--origin",
        "https://setup.example",
    ]);
    let browser = Node::builder().relays(Relays::None).bind().await.unwrap();
    browser
        .pair(&setup_page)
        .await
        .expect("the setup page pairs");
    let echo = browser.connect(gateway_addr.clone(), "echo").await.unwrap();
    let what: What = echo.call_typed("what", &()).await.unwrap();
    assert_eq!(what, (some("ana"), some("setup"), None));
    let as_page = paired(&[
        "pair", "browser", "--app", "echo", "--person", "ana", "--role", "page",
    ]);
    browser
        .pair(&as_page)
        .await
        .expect_err("a page's role never changes either");
    let what: What = echo.call_typed("what", &()).await.unwrap();
    assert_eq!(what, (some("ana"), some("setup"), None));

    // Setup narrows a device and widens it again, in place: it pairs no
    // more, and stays what it was paired as.
    let id = browser.id().to_string();
    assert_eq!(
        command(&dir.0, &["scope", &id, "--app", "other"]).unwrap(),
        format!("the phone {id} may use only other\n")
    );
    match echo.call_typed::<_, What>("what", &()).await {
        Err(CallError::Fault(f)) => assert_eq!(f.code, FaultCode::Denied),
        other => panic!("a narrowed device used what it no longer may: {other:?}"),
    }
    assert_eq!(
        command(&dir.0, &["scope", &id, "--all-apps"]).unwrap(),
        format!("the phone {id} may use all apps\n")
    );
    let what: What = echo.call_typed("what", &()).await.unwrap();
    assert_eq!(what, (some("ana"), some("setup"), None));
    // Nothing at all: refused, still paired as it was, and given again.
    assert_eq!(
        command(&dir.0, &["scope", &id, "--nothing"]).unwrap(),
        format!("the phone {id} may use nothing\n")
    );
    match echo.call_typed::<_, What>("what", &()).await {
        Err(CallError::Fault(f)) => assert_eq!(f.code, FaultCode::Denied),
        other => panic!("a device that may use nothing was served: {other:?}"),
    }
    command(&dir.0, &["scope", &id, "--app", "echo"]).unwrap();
    let what: What = echo.call_typed("what", &()).await.unwrap();
    assert_eq!(what, (some("ana"), some("setup"), None));
    let stranger = NodeKey::generate().public().to_string();
    for args in [
        &["scope", &stranger, "--app", "echo"][..],
        &["scope", &id][..],
        &["scope", &id, "--app", "echo", "--all-apps"][..],
        &["scope", &id, "--app", "echo", "--role", "app"][..],
        &["scope", &id, "--app", "echo", "--person", "bo"][..],
        &["scope", "not-a-key", "--app", "echo"][..],
    ] {
        assert!(command(&dir.0, args).is_err(), "{args:?}");
    }
    assert!(!command(&dir.0, &["status"]).unwrap().contains(&stranger));

    let lines = [
        format!("{} ana's app, may use only echo", phone.id()),
        format!("{} the service setup, may use only echo", setup.id()),
        format!(
            "{} ana's setup at https://setup.example, may use only echo",
            browser.id()
        ),
    ];
    let status = command(&dir.0, &["status"]).unwrap();
    assert!(lines.iter().all(|l| status.contains(l)), "{status}");
    // Nothing stays nothing when the gateway starts again.
    command(&dir.0, &["scope", &phone.id().to_string(), "--nothing"]).unwrap();
    gateway.stop();
    let (_gateway, _) = start(&dir.0);
    let status = command(&dir.0, &["status"]).unwrap();
    assert!(lines[1..].iter().all(|l| status.contains(l)), "{status}");
    let nothing = format!("{} ana's app, may use nothing", phone.id());
    assert!(status.contains(&nothing), "{status}");

    phone.shutdown().await;
    setup.shutdown().await;
    browser.shutdown().await;
    back_end.shutdown().await;
}

/// Every device's requests say who it is in the home, from a household made
/// by hand until setup gives one; setup's copy alone says from then on, a
/// removed name is never paired again, and after a restart no device is
/// served until setup gives the copy again.
#[tokio::test(flavor = "multi_thread")]
async fn the_household_reaches_the_back_end_and_setup_alone_says_it() {
    let dir = Scratch::new();
    let (gateway, _) = start(&dir.0);

    assert!(command(&dir.0, &["pair", "phone", "--app", "echo", "--owner"]).is_err());
    assert!(command(
        &dir.0,
        &["pair", "service", "s", "--app", "echo", "--owner"]
    )
    .is_err());
    assert!(command(&dir.0, &["household", "set", "x"]).is_err());
    assert!(
        command(&dir.0, &["household", "set", "3", "ana=owner bo=owner"]).is_err(),
        "each of setup's words is one word"
    );
    assert!(command(&dir.0, &["household", "set", "3", ""]).is_err());
    assert!(command(&dir.0, &["household", "set"]).is_err());
    // A word that starts with `-` reaches the gateway, a name, not a flag.
    let e = command(&dir.0, &["household", "set", "x", "-bo=owner"]).unwrap_err();
    assert!(!e.contains("unknown argument"), "{e}");

    let back_end_ticket = ticket(&dir.0, "back-end");
    let back_end = Node::builder()
        .relays(Relays::None)
        .serve(
            "echo",
            Methods::new().typed("home", |caller, (): ()| async move {
                let get = |key: &str| match &caller.claims {
                    Value::Map(entries) => entries.iter().find_map(|(k, v)| match (k, v) {
                        (Value::Text(k), Value::Bool(b)) if k == key => Some(*b),
                        _ => None,
                    }),
                    _ => None,
                };
                Ok((get("household"), get("minor"), get("owner")))
            }),
        )
        .behind_gateway(back_end_ticket.addr.clone())
        .bind()
        .await
        .unwrap();
    back_end
        .pair_gateway(&back_end_ticket)
        .await
        .expect("pairs");
    let mut registration = back_end.registration().unwrap();
    tokio::time::timeout(
        Duration::from_secs(10),
        registration.wait_for(|r| *r == Registration::Registered),
    )
    .await
    .expect("registers in time")
    .unwrap();

    type Home = (Option<bool>, Option<bool>, Option<bool>);
    let paired = |args: &[&str]| -> Ticket {
        command(&dir.0, args)
            .expect("a ticket")
            .trim()
            .parse()
            .unwrap()
    };
    let device = |args: Vec<&'static str>| {
        let ticket = paired(&args);
        async move {
            let node = Node::builder().relays(Relays::None).bind().await.unwrap();
            let at = node.pair(&ticket).await.expect("pairs");
            (node, at)
        }
    };
    async fn home_of(node: &Node, at: &kuri_link::PeerAddr) -> Result<Home, CallError> {
        match node.connect(at.clone(), "echo").await {
            Ok(echo) => echo.call_typed("home", &()).await,
            Err(e) => panic!("connecting: {e}"),
        }
    }

    // By hand: an owner, a person named and nothing more (a minor), and a
    // device for no one.
    let (ana, at) = device(vec![
        "pair", "phone", "--app", "echo", "--person", "ana", "--owner",
    ])
    .await;
    let (bo, _) = device(vec!["pair", "phone", "--app", "echo", "--person", "bo"]).await;
    let (anyone, _) = device(vec!["pair", "phone", "--app", "echo"]).await;
    let (setup, _) = device(vec!["pair", "service", "setup", "--app", "echo"]).await;
    // An adult by hand, and a second device for ana, who stays an owner.
    let (eve, _) = device(vec![
        "pair", "phone", "--app", "echo", "--person", "eve", "--adult",
    ])
    .await;
    let (ana2, _) = device(vec!["pair", "phone", "--app", "echo", "--person", "ana"]).await;
    let yes = Some;
    assert_eq!(
        home_of(&eve, &at).await.unwrap(),
        (yes(true), yes(false), yes(false))
    );
    assert_eq!(
        home_of(&ana2, &at).await.unwrap(),
        (yes(true), yes(false), yes(true))
    );
    assert_eq!(
        home_of(&ana, &at).await.unwrap(),
        (yes(true), yes(false), yes(true))
    );
    assert_eq!(
        home_of(&bo, &at).await.unwrap(),
        (yes(true), yes(true), yes(false))
    );
    assert_eq!(
        home_of(&anyone, &at).await.unwrap(),
        (yes(false), yes(true), yes(false))
    );

    // Setup gives the household: ana an owner, bo removed.
    let set = ["household", "set", "3", "ana=owner", "bo=removed"];
    assert_eq!(command(&dir.0, &set).unwrap(), "household 3\n");
    // Bo's device is still paired, and refused at the gateway's door.
    match home_of(&bo, &at).await {
        Err(CallError::Fault(f)) => {
            assert_eq!(f.code, FaultCode::Denied);
            assert!(f.message.contains("bo was removed"), "{}", f.message);
        }
        other => panic!("a removed person's device was served: {other:?}"),
    }
    assert!(command(
        &dir.0,
        &["pair", "phone", "--app", "echo", "--person", "bo"]
    )
    .is_err());
    let adult = [
        "pair", "phone", "--app", "echo", "--person", "cy", "--adult",
    ];
    assert!(
        command(&dir.0, &adult).is_err(),
        "setup's household alone says"
    );
    assert!(command(&dir.0, &["household", "set", "2", "ana=owner"]).is_err());
    let shown = command(&dir.0, &["household"]).unwrap();
    assert!(
        shown.contains("from setup at 3 (1):\n  ana, an owner"),
        "{shown}"
    );
    // A person setup has not named may still be paired for, as the
    // narrowest, and the household stays setup's.
    let (cy, _) = device(vec!["pair", "phone", "--app", "echo", "--person", "cy"]).await;
    assert_eq!(
        home_of(&cy, &at).await.unwrap(),
        (yes(false), yes(true), yes(false))
    );
    assert!(command(&dir.0, &["household"]).unwrap().contains("(1):"));
    // A ticket issued for dan before setup removed dan pairs no one.
    let late = paired(&["pair", "phone", "--app", "echo", "--person", "dan"]);
    let set = [
        "household",
        "set",
        "4",
        "ana=owner",
        "bo=removed",
        "dan=removed",
    ];
    assert_eq!(command(&dir.0, &set).unwrap(), "household 4\n");
    let node = Node::builder().relays(Relays::None).bind().await.unwrap();
    assert!(node.pair(&late).await.is_err(), "dan was removed");
    node.shutdown().await;
    // Nor can setup forget a removal.
    assert!(command(
        &dir.0,
        &["household", "set", "5", "ana=owner", "dan=removed"]
    )
    .is_err());

    // Started again: held until setup gives the household again. The
    // gateway refuses at its door, before any back end is asked.
    gateway.stop();
    let (_gateway, _) = start(&dir.0);
    let status = command(&dir.0, &["status"]).unwrap();
    assert!(
        status.contains("held until setup gives it again"),
        "{status}"
    );
    match home_of(&ana, &at).await {
        Err(CallError::Fault(f)) => {
            assert_eq!(f.code, FaultCode::Denied);
            assert!(f.message.contains("setup"), "{}", f.message);
        }
        other => panic!("a held gateway served a device: {other:?}"),
    }
    assert!(matches!(
        home_of(&anyone, &at).await,
        Err(CallError::Fault(f)) if f.code == FaultCode::Denied
    ));
    assert!(
        command(
            &dir.0,
            &["pair", "phone", "--app", "echo", "--person", "ana"]
        )
        .is_err(),
        "held: no device is paired for a person"
    );
    // Setup's own client is served while held, once the back end has
    // registered with the new gateway: it names no one.
    let home = loop {
        match home_of(&setup, &at).await {
            Ok(home) => break home,
            Err(CallError::Fault(f)) if f.code == FaultCode::Unavailable => {
                tokio::time::sleep(Duration::from_millis(100)).await
            }
            Err(e) => panic!("{e}"),
        }
    };
    assert_eq!(home, (None, None, None));
    command(&dir.0, &set).unwrap();
    assert_eq!(
        home_of(&ana, &at).await.unwrap(),
        (yes(true), yes(false), yes(true))
    );

    for node in [ana, ana2, bo, anyone, setup, cy, eve] {
        node.shutdown().await;
    }
    back_end.shutdown().await;
}

/// A gateway that crashed closes nothing, and the one started in its place
/// does not know the old connections. The back end behind it finds out from
/// the silence on its own connection, and must do so within seconds: until
/// it registers again, the gateway answers every phone `unavailable`.
#[tokio::test(flavor = "multi_thread")]
async fn after_the_gateway_crashed_its_back_end_registers_again_within_seconds() {
    let dir = Scratch::new();
    let (gateway, _) = start(&dir.0);
    let back_end_ticket = ticket(&dir.0, "back-end");
    let back_end = Node::builder()
        .relays(Relays::None)
        .serve(
            "echo",
            Methods::new().unary("echo", |_, args| async move { Ok(args) }),
        )
        .behind_gateway(back_end_ticket.addr.clone())
        .bind()
        .await
        .unwrap();
    back_end
        .pair_gateway(&back_end_ticket)
        .await
        .expect("pairs");
    let mut registration = back_end.registration().unwrap();
    tokio::time::timeout(
        Duration::from_secs(10),
        registration.wait_for(|r| *r == Registration::Registered),
    )
    .await
    .expect("registers in time")
    .unwrap();

    // Quiet for longer than its idle timeout, the connection holds: the
    // keep-alives carry it.
    registration.borrow_and_update();
    tokio::time::sleep(Duration::from_secs(10)).await;
    assert!(
        !registration.has_changed().unwrap(),
        "the registration dropped while the connection was quiet"
    );

    // SIGKILL, as by a crash, and at once a new gateway on the same key and
    // port, as a supervisor would start one.
    drop(gateway);
    let crashed = tokio::time::Instant::now();
    let (_gateway, _) = start(&dir.0);
    let served = format!("echo served by {}", back_end.id());
    while !command(&dir.0, &["status"]).unwrap().contains(&served) {
        assert!(
            crashed.elapsed() < Duration::from_secs(40),
            "the back end never registered again"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let after = crashed.elapsed();
    assert!(
        after < Duration::from_secs(10),
        "the back end registered again {after:?} after the crash"
    );

    back_end.shutdown().await;
}

/// A registration lost to silence says nothing against dialing again soon,
/// however short it held. So a back end whose gateway crashes again and again,
/// each time soon after it registered, registers again within seconds each
/// time, as one does on a path that keeps dropping out.
#[tokio::test(flavor = "multi_thread")]
async fn however_often_the_gateway_crashes_its_back_end_registers_again_within_seconds() {
    let dir = Scratch::new();
    let (mut gateway, _) = start(&dir.0);
    let back_end_ticket = ticket(&dir.0, "back-end");
    let back_end = Node::builder()
        .relays(Relays::None)
        .serve(
            "echo",
            Methods::new().unary("echo", |_, args| async move { Ok(args) }),
        )
        .behind_gateway(back_end_ticket.addr.clone())
        .bind()
        .await
        .unwrap();
    back_end
        .pair_gateway(&back_end_ticket)
        .await
        .expect("pairs");
    let mut registration = back_end.registration().unwrap();
    tokio::time::timeout(
        Duration::from_secs(10),
        registration.wait_for(|r| *r == Registration::Registered),
    )
    .await
    .expect("registers in time")
    .unwrap();

    // Each crash comes as soon as the back end has registered again. Were
    // those short registrations failures, the waits would have doubled to 8
    // seconds by the fourth.
    let served = format!("echo served by {}", back_end.id());
    for crash in 1..=4 {
        drop(gateway);
        let crashed = tokio::time::Instant::now();
        (gateway, _) = start(&dir.0);
        while !command(&dir.0, &["status"]).unwrap().contains(&served) {
            assert!(
                crashed.elapsed() < Duration::from_secs(40),
                "the back end never registered again after crash {crash}"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let after = crashed.elapsed();
        assert!(
            after < Duration::from_secs(10),
            "the back end registered again {after:?} after crash {crash}"
        );
    }

    back_end.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_gateway_listens_on_one_address_when_told() {
    let dir = Scratch::new();
    let (_gateway, ready) = start_with(&dir.0, &["--bind", "127.0.0.1"]);
    let port = ready.rsplit(' ').next().unwrap();

    let status = command(&dir.0, &["status"]).unwrap();
    let addresses: Vec<&str> = status
        .lines()
        .filter_map(|line| line.trim().strip_prefix("address "))
        .collect();
    assert_eq!(addresses, [format!("127.0.0.1:{port}")], "{status}");

    let phone = Node::builder()
        .relays(Relays::None)
        .bind_addr("127.0.0.1:0".parse().unwrap())
        .bind()
        .await
        .unwrap();
    phone
        .pair(&ticket(&dir.0, "phone"))
        .await
        .expect("the phone pairs over loopback");
    phone.shutdown().await;
}

/// As in a container, whose machine publishes the gateway's port.
#[tokio::test(flavor = "multi_thread")]
async fn a_phone_reaches_the_gateway_at_an_address_only_its_owner_knows() {
    let outside = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let published = outside.local_addr().unwrap();
    let dir = Scratch::new();
    let args = ["--bind", "127.0.0.1", "--address", &published.to_string()];
    let (_gateway, ready) = start_with(&dir.0, &args);
    let port: u16 = ready.rsplit(' ').next().unwrap().parse().unwrap();
    let inside = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    inside.connect(("127.0.0.1", port)).await.unwrap();
    tokio::spawn(async move {
        let (mut up, mut down, mut phone) = (vec![0; 65536], vec![0; 65536], None);
        loop {
            tokio::select! {
                Ok((n, from)) = outside.recv_from(&mut up) => {
                    phone = Some(from);
                    let _ = inside.send(&up[..n]).await;
                }
                Ok(n) = inside.recv(&mut down) => {
                    if let Some(phone) = phone {
                        let _ = outside.send_to(&down[..n], phone).await;
                    }
                }
            }
        }
    });

    let status = command(&dir.0, &["status"]).unwrap();
    assert!(
        status.contains(&format!("address {published}\n")),
        "{status}"
    );
    let mut ticket = ticket(&dir.0, "phone");
    assert!(ticket.addr.addrs.contains(&published));
    // Of all it names, the phone's network leads only to that one.
    ticket.addr.addrs.retain(|a| *a == published);
    let phone = Node::builder()
        .relays(Relays::None)
        .bind_addr("127.0.0.1:0".parse().unwrap())
        .bind()
        .await
        .unwrap();
    phone.pair(&ticket).await.expect("the phone pairs there");
    phone.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_gateway_tells_its_relay_to_carry_what_is_paired_and_nothing_else() {
    let dir = Scratch::new();
    let at = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .to_string();
    let (_gateway, ready) = start_with(&dir.0, &["--relay-access", &at]);
    let gateway = ready.split(' ').nth(1).unwrap();
    assert!(carries(&at, gateway), "the gateway itself");
    assert!(!carries(&at, &NodeKey::generate().public().to_string()));

    let phone = Node::builder().relays(Relays::None).bind().await.unwrap();
    let id = phone.id().to_string();
    assert!(!carries(&at, &id), "a phone not yet paired");
    phone.pair(&ticket(&dir.0, "phone")).await.unwrap();
    assert!(carries(&at, &id), "a paired phone");
    command(&dir.0, &["unpair", &id]).unwrap();
    assert!(!carries(&at, &id), "an unpaired phone");

    let back_end_ticket = ticket(&dir.0, "back-end");
    let back_end = Node::builder()
        .relays(Relays::None)
        .serve("echo", Methods::new())
        .behind_gateway(back_end_ticket.addr.clone())
        .bind()
        .await
        .unwrap();
    let back_end_id = back_end.id().to_string();
    assert!(!carries(&at, &back_end_id), "a back end not yet paired");
    back_end.pair_gateway(&back_end_ticket).await.unwrap();
    assert!(carries(&at, &back_end_id), "a paired back end");

    // Only the relay's question gets an answer.
    assert_eq!(relay_check(&at, "GET", Some(gateway)).0, 405);
    assert_eq!(relay_check(&at, "POST", None).0, 400);
    assert_eq!(relay_check(&at, "POST", Some("not-a-key")).0, 400);

    phone.shutdown().await;
    back_end.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_relay_carries_a_browser_tickets_temporary_key_until_it_is_redeemed() {
    let dir = Scratch::new();
    let at = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .to_string();
    let (_gateway, _ready) = start_with(&dir.0, &["--relay-access", &at]);

    let phone_ticket = ticket(&dir.0, "phone");
    assert!(phone_ticket.key.is_none(), "a phone ticket stays as it was");

    let ticket = ticket(&dir.0, "browser");
    let temporary = ticket.key.clone().expect("a browser ticket carries a key");
    let temporary_id = temporary.public().to_string();
    assert!(carries(&at, &temporary_id), "while the ticket is live");

    let browser = Node::builder().relays(Relays::None).bind().await.unwrap();
    let id = browser.id().to_string();
    assert!(!carries(&at, &id), "not before it pairs");
    browser.pair(&ticket).await.expect("pairs");
    assert!(carries(&at, &id), "the browser, once paired");
    assert!(
        !carries(&at, &temporary_id),
        "the temporary key, once redeemed"
    );
    assert!(
        command(&dir.0, &["status"]).unwrap().contains(&id),
        "listed among the phones"
    );

    // `iroh-relay` does not say a connection's origin, so a device bound
    // to a web page's origin, and its ticket's temporary key, are never
    // carried through it.
    let bound: Ticket = command(
        &dir.0,
        &[
            "pair",
            "browser",
            "--all-apps",
            "--role",
            "setup",
            "--origin",
            "https://setup.example",
        ],
    )
    .unwrap()
    .trim()
    .parse()
    .unwrap();
    let bound_temporary = bound.key.clone().unwrap().public().to_string();
    assert!(!carries(&at, &bound_temporary));
    let page = Node::builder().relays(Relays::None).bind().await.unwrap();
    page.pair(&bound)
        .await
        .expect("pairs, not through the relay");
    assert!(!carries(&at, &page.id().to_string()));

    browser.shutdown().await;
    page.shutdown().await;
}

#[test]
fn the_relay_check_stays_on_this_machine() {
    let dir = Scratch::new();
    let refused = Command::new(PROGRAM)
        .arg("--dir")
        .arg(&dir.0)
        .args(["--relay-access", "192.0.2.1:3341"])
        .output()
        .unwrap();
    assert!(!refused.status.success());
    let said = String::from_utf8_lossy(&refused.stderr);
    assert!(said.contains("not a loopback address"), "{said}");
    assert!(!dir.0.exists(), "nothing is written");
}

#[test]
fn the_gateway_refuses_a_directory_other_users_can_open() {
    let dir = Scratch::new();
    std::fs::create_dir(&dir.0).unwrap();
    let mode = |bits| std::fs::set_permissions(&dir.0, std::fs::Permissions::from_mode(bits));
    mode(0o755).unwrap();
    let mut refused = Gateway(
        Command::new(PROGRAM)
            .arg("--dir")
            .arg(&dir.0)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let status = (0..100)
        .find_map(|_| {
            let status = refused.0.try_wait().unwrap();
            if status.is_none() {
                std::thread::sleep(Duration::from_millis(100));
            }
            status
        })
        .expect("the gateway refuses to start");
    assert!(!status.success());
    let mut said = String::new();
    refused
        .0
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut said)
        .unwrap();
    assert!(said.contains("chmod 700"), "{said}");
    assert!(!dir.0.join("key").exists(), "nothing is written there");

    mode(0o700).unwrap();
    let (gateway, ready) = start(&dir.0);
    assert!(ready.starts_with("gateway "), "{ready}");
    gateway.stop();
}

/// The relay the gateway serves itself carries a native device it paired,
/// and never a key bound to a web page's origin to a client that names no
/// origin, as a native one names none.
#[tokio::test(flavor = "multi_thread")]
async fn the_gateways_own_relay_carries_each_key_from_where_it_lives() {
    let dir = Scratch::new();
    let at = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .to_string();
    let url: RelayUrl = format!("http://{at}").parse().unwrap();
    let relay_arg = url.to_string();
    let (gateway, _) = start_with(&dir.0, &["--serve-relay", &at, "--relay", &relay_arg]);
    let through_relay = |mut ticket: Ticket| {
        ticket.addr = PeerAddr::new(ticket.addr.id).with_relay(url.clone());
        ticket
    };
    let relayed = || async {
        Node::builder()
            .relays(Relays::Custom(vec![url.clone()]))
            .bind()
            .await
            .unwrap()
    };

    // A browser ticket for a page bound to no origin: carried natively too.
    let page = relayed().await;
    let ticket = command(&dir.0, &["pair", "browser", "--all-apps", "--role", "page"]).unwrap();
    let ticket = through_relay(ticket.trim().parse().unwrap());
    tokio::time::timeout(Duration::from_secs(30), page.pair(&ticket))
        .await
        .expect("pairs in time")
        .expect("pairs through the relay");

    // A setup page's ticket, bound to its origin: its temporary key is never
    // carried for a client that names no origin, so it pairs nothing.
    let native = relayed().await;
    let ticket = command(
        &dir.0,
        &[
            "pair",
            "browser",
            "--all-apps",
            "--role",
            "setup",
            "--origin",
            "https://setup.example",
        ],
    )
    .unwrap();
    let ticket = through_relay(ticket.trim().parse().unwrap());
    let paired = tokio::time::timeout(Duration::from_secs(10), native.pair(&ticket)).await;
    assert!(!matches!(paired, Ok(Ok(_))), "{paired:?}");
    assert!(!command(&dir.0, &["status"])
        .unwrap()
        .contains(&native.id().to_string()));

    page.shutdown().await;
    native.shutdown().await;
    // Stopped, it stops its relay as well, and in time.
    gateway.stop();
    assert!(
        std::net::TcpListener::bind(&at).is_ok(),
        "the relay's address is free"
    );
}

/// A page whose browser keeps its key reaches the gateway through the
/// gateway's own relay as a key of the moment, for as long as it is paired.
#[tokio::test(flavor = "multi_thread")]
async fn a_page_whose_key_only_signs_is_carried_and_served_until_it_is_unpaired() {
    let dir = Scratch::new();
    let at = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .to_string();
    let url: RelayUrl = format!("http://{at}").parse().unwrap();
    let relay_arg = url.to_string();
    let (_gateway, _) = start_with(&dir.0, &["--serve-relay", &at, "--relay", &relay_arg]);
    let back_end_ticket = ticket(&dir.0, "back-end");
    let back_end = Node::builder()
        .relays(Relays::None)
        .serve(
            "echo",
            Methods::new().typed("whoami", |caller, (): ()| async move {
                Ok(caller.peer().map(|p| p.to_string()))
            }),
        )
        .behind_gateway(back_end_ticket.addr.clone())
        .bind()
        .await
        .unwrap();
    back_end
        .pair_gateway(&back_end_ticket)
        .await
        .expect("pairs");
    let mut registration = back_end.registration().unwrap();
    let registered = registration.wait_for(|r| *r == Registration::Registered);
    tokio::time::timeout(Duration::from_secs(30), registered)
        .await
        .expect("registers in time")
        .unwrap();

    let key = NodeKey::generate();
    let loaded = || Node::builder().identity(key.clone()).bind();
    let page = loaded().await.unwrap();
    let ticket = command(&dir.0, &["pair", "browser", "--all-apps", "--role", "page"]).unwrap();
    let mut ticket: Ticket = ticket.trim().parse().unwrap();
    // Through the relay alone, as from a page.
    ticket.addr = PeerAddr::new(ticket.addr.id).with_relay(url);
    let gateway = page.pair(&ticket).await.expect("pairs");
    let id = key.public().to_string();
    assert!(command(&dir.0, &["status"]).unwrap().contains(&id));
    let echo = page.connect(gateway.clone(), "echo").await.unwrap();
    let caller: Option<String> = echo.call_typed("whoami", &()).await.unwrap();
    assert_eq!(caller.as_ref(), Some(&id));

    command(&dir.0, &["unpair", &id]).unwrap();
    let e = echo.call("whoami", Value::Null).await.unwrap_err();
    assert!(
        matches!(&e, CallError::Fault(f) if f.code == FaultCode::Denied),
        "{e}"
    );
    let reloaded = loaded().await.unwrap();
    let refused = reloaded.connect(gateway, "echo").await.unwrap_err();
    assert!(
        matches!(&refused, Error::Refused { fault, .. } if fault.code == FaultCode::Denied),
        "{refused}"
    );

    for node in [page, reloaded, back_end] {
        node.shutdown().await;
    }
}

/// Setup keeps a ticket's name, asks the gateway whom it paired, and
/// withdraws one not yet redeemed, for a phone or a back end alike.
#[tokio::test(flavor = "multi_thread")]
async fn setup_asks_after_a_ticket_by_its_name_and_withdraws_it() {
    let dir = Scratch::new();
    let (_gateway, _) = start(&dir.0);
    let issue =
        |args: &[&str]| -> Ticket { command(&dir.0, args).unwrap().trim().parse().unwrap() };

    let phone_ticket = issue(&["pair", "phone", "--app", "echo", "--person", "ana"]);
    let id = phone_ticket.id();
    assert_eq!(command(&dir.0, &["ticket", &id]).unwrap(), "live\n");
    let phone = Node::builder().relays(Relays::None).bind().await.unwrap();
    phone.pair(&phone_ticket).await.expect("pairs");
    assert_eq!(
        command(&dir.0, &["ticket", &id]).unwrap(),
        format!("redeemed {}\n", phone.id())
    );
    assert!(command(&dir.0, &["withdraw", &id]).is_err(), "spent");

    let withdrawn = issue(&["pair", "browser", "--app", "echo"]);
    assert_eq!(
        command(&dir.0, &["withdraw", &withdrawn.id()]).unwrap(),
        format!("withdrew the ticket {}\n", withdrawn.id())
    );
    assert_eq!(
        command(&dir.0, &["ticket", &withdrawn.id()]).unwrap(),
        "gone\n"
    );
    let late = Node::builder().relays(Relays::None).bind().await.unwrap();
    late.pair(&withdrawn)
        .await
        .expect_err("a withdrawn ticket pairs nothing");

    let back_end = ticket(&dir.0, "back-end");
    assert_eq!(
        command(&dir.0, &["ticket", &back_end.id()]).unwrap(),
        "live\n"
    );
    command(&dir.0, &["withdraw", &back_end.id()]).unwrap();
    assert_eq!(
        command(&dir.0, &["ticket", &back_end.id()]).unwrap(),
        "gone\n"
    );
    let unknown = "0".repeat(32);
    assert_eq!(command(&dir.0, &["ticket", &unknown]).unwrap(), "gone\n");
    for name in ["", "a b", "a\nb"] {
        assert!(command(&dir.0, &["ticket", name]).is_err(), "{name:?}");
        assert!(command(&dir.0, &["withdraw", name]).is_err(), "{name:?}");
    }

    // A back end's ticket names the back end it paired.
    let back_end_ticket = ticket(&dir.0, "back-end");
    let server = Node::builder()
        .relays(Relays::None)
        .serve("echo", Methods::new())
        .behind_gateway(back_end_ticket.addr.clone())
        .bind()
        .await
        .unwrap();
    server.pair_gateway(&back_end_ticket).await.expect("pairs");
    assert_eq!(
        command(&dir.0, &["ticket", &back_end_ticket.id()]).unwrap(),
        format!("redeemed {}\n", server.id())
    );
    server.shutdown().await;

    // And `pair` gives the name beside the ticket.
    let out = Command::new(PROGRAM)
        .arg("--dir")
        .arg(&dir.0)
        .args(["pair", "phone", "--app", "echo"])
        .output()
        .unwrap();
    let printed: Ticket = String::from_utf8(out.stdout)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let said = String::from_utf8(out.stderr).unwrap();
    assert!(said.contains(&format!("named {},", printed.id())), "{said}");

    phone.shutdown().await;
    late.shutdown().await;
}
