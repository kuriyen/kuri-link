//! A home's gateway on its own: phones pair with it once and reach every back
//! end behind it, and the back ends dial out to it and listen for nothing.
//!
//! ```text
//! kuri-link-gateway [--dir DIR] [--port PORT] [--bind ADDR] [--address ADDR:PORT]...
//!                   [--relay URL]... [--port-mapping] [--local-discovery] [--relay-access ADDR]
//!                   [--serve-relay ADDR]
//! kuri-link-gateway [--dir DIR] pair phone|browser (--app APP[/METHOD]]... | --all-apps | --nothing) [--person NAME [--adult | --owner]] [--role ROLE] [--origin ORIGIN]
//! kuri-link-gateway [--dir DIR] pair service NAME (--app APP[/METHOD]]... | --all-apps | --nothing)
//! kuri-link-gateway [--dir DIR] pair agent NAME --person WHO (--app APP[/METHOD]]... | --all-apps | --nothing)
//! kuri-link-gateway [--dir DIR] pair back-end
//! kuri-link-gateway [--dir DIR] household [set NUMBER WORD...]
//! kuri-link-gateway [--dir DIR] status
//! kuri-link-gateway [--dir DIR] scope KEY (--app APP[/METHOD]]... | --all-apps | --nothing)
//! kuri-link-gateway [--dir DIR] ticket NAME
//! kuri-link-gateway [--dir DIR] withdraw NAME
//! kuri-link-gateway [--dir DIR] unpair KEY
//! ```
//!
//! Without a command, it runs the gateway until it is stopped. DIR holds what
//! the gateway keeps across restarts: its key, its port, the phones and back
//! ends paired with it, and which back end serves each app. It also holds the
//! socket through which the commands reach the running gateway, so only the
//! user who runs the gateway can use them: it refuses a DIR that other users
//! can open. DIR defaults to
//! `$XDG_STATE_HOME/kuri-link-gateway`, or `~/.local/state/kuri-link-gateway`.
//!
//! The gateway listens on every interface, on a port picked when it first
//! starts and kept from then on, so that its address stays the same; `--port`
//! picks one instead. `--bind ADDR` listens on that one address, on the same
//! port: `0.0.0.0` keeps the gateway to IPv4, and `127.0.0.1` leaves it
//! reachable from other machines only through its relays. Any other address
//! needs a `--relay` as well, or leave `--bind` out: when the address goes
//! away, as when WiFi drops and its lease lapses, a gateway with no relay to
//! fall back on loses its endpoint for good, and exits with an error.
//!
//! `--address ADDR:PORT` says where else the gateway is reached, which it
//! cannot see by itself: in a container, the address of the machine and the
//! port it publishes the gateway's on. Tickets carry it, and so does what the
//! gateway tells the devices and back ends that are paired. It is taken as it
//! is, so when the machine's address changes, start the gateway with the new
//! one; those already paired are told it once they reach the gateway another
//! way, as through a relay.
//!
//! `--relay`, `--port-mapping` and `--local-discovery` work as for
//! `kuri-link-echo-server`: a relay you run keeps the gateway reachable from
//! outside, the router can be asked to forward its port, and mDNS announces
//! it on the home network, where back ends then find it whatever its address
//! there has become.
//!
//! Run the gateway under a supervisor that starts it again when it exits with
//! an error, a few seconds later and without giving up: started while its
//! `--bind` address is still gone, it cannot bind it and exits at once. With
//! systemd, `Restart=on-failure` alone gives up within a second, since it
//! restarts after 100 ms and stops after 5 starts in 10 seconds; add
//! `RestartSec=5s`.
//!
//! `--relay-access ADDR` lets an `iroh-relay` on this machine ask the gateway
//! whom to carry: give the relay `access.http.url = "http://ADDR/"`. It then
//! carries the gateway, and the phones and back ends paired with it as they
//! are paired when it asks, and no one else, so pairing a phone is all it
//! takes for the relay to carry it away from home. The relay asks when a
//! device connects to it: an unpaired one keeps a connection it already has
//! until it next connects, and the gateway refuses its requests meanwhile.
//! ADDR is a loopback address, because the check carries no secret.
//! `iroh-relay` does not tell the gateway a connection's origin, so the
//! gateway takes every key it asks about as a native client's, and a device
//! bound to a web page's origin (`--origin`, below) is never carried by it.
//! Nor is a web page whose browser keeps its key: it connects as another key
//! and says so to the relay, which does not pass that on either.
//!
//! `--serve-relay ADDR` serves a relay from the gateway itself, on ADDR, as
//! plain HTTP. It carries what `--relay-access` would, and sees each
//! connection's `Origin` header besides, so it carries each key only from
//! where it lives: a device bound to a web page's origin only from a browser
//! on that origin; an app, a service's client, a back end and the gateway
//! only from a native client, which names no origin. It also carries a web page
//! whose browser keeps its key and gives it to no one: such a page connects as
//! a key made for the visit, and shows a statement, signed by the paired key,
//! that this one speaks for it. The gateway checks it, and carries the page
//! where and while it would carry the paired key. A web page on `https://`
//! reaches a relay only over TLS, so put a TLS proxy in front of ADDR (one
//! that passes the `Origin` header on, as they do) and give its `https://`
//! address with `--relay`, which the gateway's tickets then carry.
//!
//! `pair phone` asks the running gateway for a ticket a phone redeems, and
//! `pair back-end` for one a back end redeems; each pairs one device within
//! ten minutes. The ticket is printed on one line, and on a terminal it is
//! drawn as a QR code as well. A phone ticket works only where the phone can
//! reach the gateway without the relay, which in practice means at home: the
//! relay does not carry a device before it is paired.
//!
//! `pair browser` asks for a ticket a web page redeems, which reaches the
//! gateway only through a relay. The ticket carries a temporary key, which
//! the relay carries while the ticket is live; the page connects as it and
//! pairs its own key, and the temporary one is void from then on. Such a
//! ticket pairs from anywhere the relay reaches, so it is worth more to
//! whoever sees it than a phone ticket shown at home; pass it as a secret,
//! and in a link only after the `#`. The page is then listed among the
//! phones, by the key it paired, whichever key it connects as later.
//!
//! `--app` limits what the phone or browser that redeems the ticket may use,
//! once paired, to the apps and methods named: `--app pub` allows every
//! method of `pub`, `--app pub/get` that one method. Repeat it to name more.
//! A phone or browser is paired with `--app`, or with `--all-apps` to let it
//! use every app behind the gateway, now and later: nothing is granted
//! without being named, so a device given more than it needs is a choice
//! someone made, never a default. `--nothing` pairs it for no app at all, to
//! be given some later with `scope`. Which methods of an app only read is the
//! app's to say; the gateway knows only names.
//!
//! `--person NAME` pairs the device as that person's: the gateway then tells
//! every back end it forwards the device's requests to whose it is, in the
//! claims, as `{"person": NAME}`, and a back end that keeps things per person
//! (where each reader is in a book) keeps them under NAME. A name is 1 to 64
//! bytes of a-z, 0-9 and `-`; give one name to one person only, and never
//! again to someone else. A device paired again without `--person` stays
//! whose it was. In the phones file a person is the word `@NAME` on the
//! key's line.
//!
//! `--role ROLE` says what the device is for: `app`, the native app on a
//! person's phone or computer; `setup`, a home's setup page; `page`, an
//! app's web page; or `preview`, a preview page. The gateway says the role
//! in the claims of every request the device makes, as `{"role": ROLE}`,
//! beside its person if it has one, and each back end decides what the role
//! may use; the gateway knows only names. A device paired without `--role`
//! is a `preview` one, the narrowest, and so is one paired before roles. A
//! device's role never changes: a device already paired that redeems a
//! ticket for another role is refused, and the ticket is spent. Unpair it,
//! and pair it again, to give it another. In the phones file the role is
//! the word `@role:ROLE`.
//!
//! `--origin ORIGIN`, with `pair browser`, binds the device to the web page
//! it lives in, such as `https://setup.example`: a relay that tells the
//! gateway each connection's origin carries the ticket's temporary key and
//! the device only from a browser on that origin, so the ticket opened on
//! any other page pairs nothing that can reach the gateway. A setup page's
//! ticket must name its origin. A device bound to none is carried only from
//! a native client, which names no origin, except a `page` or `preview`
//! one, which may live in any page; an `app` is never bound to one. A
//! device's origin never changes, as its role never does. In the phones
//! file it is the word `@origin:ORIGIN`.
//!
//! `pair service NAME` asks for a ticket that pairs a back end's own client:
//! the key a service calls other services with, as a phone would, through
//! the gateway. Its requests claim `{"service": NAME, "role": "service"}`,
//! and never a person, so a back end that serves only one service, such as
//! a home's accounts served only to its setup, can tell it from every
//! device. NAME follows a person's rule. It takes `--app`, `--all-apps` or
//! `--nothing` as a phone does, and neither `--person` nor `--role`. A key paired as a
//! service stays that service's. In the phones file it is the word
//! `@service:NAME`, and such a client is listed among the phones.
//!
//! `pair agent NAME --person WHO` asks for a ticket that pairs a program
//! which acts for WHO without being a device of theirs, such as one a
//! language model drives. Its requests claim `{"agent": NAME, "for": WHO,
//! "role": "agent"}` and never a person, so a back end that knows nothing of
//! agents takes it for no one; and none of what the household says of WHO.
//! It is served only while WHO's devices would be, and while the household
//! holds WHO, who must be in it already. It takes `--app`, `--all-apps` or `--nothing` as a
//! phone does, and no `--role`. A key paired as an agent stays that agent,
//! for that person. In the phones file it is the words `@WHO @agent:NAME`,
//! and it is listed among the phones.
//!
//! **The household.** Every request a device makes also claims who it is
//! in the home: `household`, whether its person lives there; `minor`; and
//! `owner`. What the gateway's copy of the household does not hold is the
//! narrowest: not in the household, a minor, not an owner. The copy is kept
//! in DIR as `household`.
//!
//! The home's setup keeps the household and brings the copy up to date with
//! `household set NUMBER WORD...`, through the same socket, flags first:
//! each person as `NAME=minor`, `NAME=adult` or `NAME=owner`, and each name
//! removed from the household as `NAME=removed`. A number older than the
//! copy's is refused, as is the copy's own number saying something else, a
//! removed name back in the household, and a removed name no longer said to
//! be removed. From then on the copy is setup's alone. A name removed is
//! never given again: `pair` refuses `--person` for it, and a ticket issued
//! for it before the removal pairs no one. And when the gateway starts again
//! with a copy setup gave, it serves no device at all, and pairs none for a
//! person, until setup has given the copy again; services' clients are
//! served at once, so setup is never shut out. `household` alone shows the
//! copy.
//!
//! Until setup first gives one, the copy is made by hand: `--person NAME`
//! adds NAME to it as a minor, `--adult` or `--owner` with it says
//! otherwise, and whoever types the pairing chose. Once setup has given the
//! household, `--adult` and `--owner` are refused.
//!
//! `status` lists the apps that back ends registered and whether each is
//! served now, then the paired phones, each with what it may use and whose
//! it is, and back ends. `scope KEY` gives a phone already paired what
//! `--app`, `--all-apps` or `--nothing` names in place of what it had, at
//! once, open streams included, and leaves what it is paired as: how setup
//! widens or narrows a person's devices without their pairing again. A key
//! not paired is refused, never paired by it. `ticket NAME` says where the ticket of that
//! name stands, the name `pair` gives beside it and `Ticket::id` says:
//! `live`; `redeeming`, while a device that presented it is being paired;
//! `redeemed KEY` with the key it paired; or `gone` (expired,
//! withdrawn, unknown, or redeemed more than a day ago or before the gateway
//! last started). `withdraw NAME` withdraws a ticket not yet redeemed. So a
//! home's setup keeps a ticket's name, never the ticket, and learns which
//! device it paired. `unpair KEY` removes a phone or a back end
//! by the key `status` shows: a phone's open streams end at once and its next
//! request is refused, and a back end's registration ends at once and its
//! apps are released.

use std::convert::Infallible;
use std::io::IsTerminal;
use std::net::{IpAddr, SocketAddr};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use http_body_util::Full;
use hyper::body::{Bytes, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use kuri_link::{
    Gateway, Given, Household, Member, Node, PairedAs, Pairing, PeerAddr, PeerId, PeerSet, Person,
    Reach, RelayUrl, Relays, Role, Scope, Source, Statements, TicketState, WebOrigin,
};
use qrcode::render::unicode::Dense1x2;
use qrcode::QrCode;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, UnixListener, UnixStream};
use tokio::signal::unix::{signal, SignalKind};

const TICKET_TTL: Duration = Duration::from_secs(10 * 60);

/// How long to wait for the router to forward the gateway's port. A home
/// router answers within a second; one that has not answered by now will not.
const MAPPING_WAIT: Duration = Duration::from_secs(5);

/// How long a command, or the relay's access check, has to say what it wants.
const COMMAND_WAIT: Duration = Duration::from_secs(2);

/// How long a listener waits after a failed accept before it tries again, so
/// an error that lasts, such as running out of file descriptors, does not
/// spin the loop or flood the log.
const ACCEPT_RETRY: Duration = Duration::from_secs(1);

/// The headers in which `iroh-relay` names the key it is asked to carry: the
/// one it sends, and the one its documentation names.
const KEY_HEADERS: [&str; 2] = ["x-iroh-nodeid", "x-iroh-endpoint-id"];

const USAGE: &str = "usage: kuri-link-gateway [--dir DIR] [--port PORT] [--bind ADDR] \
                     [--address ADDR:PORT]... [--relay URL]... [--port-mapping] [--local-discovery] \
                     [--relay-access ADDR] [--serve-relay ADDR]\n       \
                     kuri-link-gateway [--dir DIR] pair phone|browser \
                     (--app APP[/METHOD]... | --all-apps | --nothing) [--person NAME [--adult | --owner]] \
                     [--role ROLE] [--origin ORIGIN] | \
                     pair service NAME (--app APP[/METHOD]... | --all-apps | --nothing) | \
                     pair agent NAME --person WHO (--app APP[/METHOD]... | --all-apps | --nothing) | \
                     pair back-end | \
                     household [set NUMBER WORD...] | status | \
                     scope KEY (--app APP[/METHOD]... | --all-apps | --nothing) | ticket NAME | \
                     withdraw NAME | unpair KEY";

#[tokio::main]
async fn main() {
    if let Err(e) = run().await {
        eprintln!("kuri-link-gateway: {e}");
        std::process::exit(1);
    }
}

/// How the gateway runs.
#[derive(Default)]
struct Options {
    port: Option<u16>,
    bind: Option<IpAddr>,
    addresses: Vec<SocketAddr>,
    relays: Vec<RelayUrl>,
    port_mapping: bool,
    local_discovery: bool,
    relay_access: Option<SocketAddr>,
    serve_relay: Option<SocketAddr>,
}

async fn run() -> Result<(), String> {
    let mut dir = None;
    let mut options = Options::default();
    let mut command = Vec::new();
    let mut scope = Vec::new();
    let mut whole = None;
    let mut person = None;
    let mut role = None;
    let mut member = None;
    let mut origin = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        // After `household`, words are taken as they are, flags first,
        // since a name may start with `-`; each goes as one word on the
        // control socket, so none may be empty or hold a space.
        if command.first().is_some_and(|c| c == "household") {
            if arg.is_empty() || arg.contains(char::is_whitespace) {
                return Err(format!("{arg:?}: each of setup's words is one word"));
            }
            command.push(arg);
            continue;
        }
        let mut value = || args.next().ok_or(format!("{arg} needs a value"));
        match arg.as_str() {
            "--dir" => dir = Some(PathBuf::from(value()?)),
            "--app" => scope.push(value()?),
            flag @ ("--all-apps" | "--nothing") => {
                if whole.replace(flag.to_owned()).is_some() {
                    return Err("give --all-apps or --nothing once, and not both".into());
                }
            }
            "--person" if person.is_some() => return Err("--person names one person".into()),
            "--person" => {
                person = Some(Person::new(value()?).map_err(|e| format!("--person: {e}"))?)
            }
            "--adult" | "--owner" if member.is_some() => {
                return Err("--adult and --owner: give one, once".into())
            }
            "--adult" => member = Some("--adult"),
            "--owner" => member = Some("--owner"),
            "--origin" if origin.is_some() => return Err("--origin names one origin".into()),
            "--origin" => {
                origin = Some(WebOrigin::new(&value()?).map_err(|e| format!("--origin: {e}"))?)
            }
            "--role" if role.is_some() => return Err("--role names one role".into()),
            "--role" => {
                role = Some(
                    value()?
                        .parse::<Role>()
                        .map_err(|e| format!("--role: {e}"))?,
                )
            }
            "--port" => options.port = Some(value()?.parse().map_err(|e| format!("--port: {e}"))?),
            "--bind" => options.bind = Some(value()?.parse().map_err(|e| format!("--bind: {e}"))?),
            "--address" => options
                .addresses
                .push(value()?.parse().map_err(|e| format!("--address: {e}"))?),
            "--relay" => options
                .relays
                .push(value()?.parse().map_err(|e| format!("--relay: {e}"))?),
            "--port-mapping" => options.port_mapping = true,
            "--local-discovery" => options.local_discovery = true,
            "--serve-relay" => {
                options.serve_relay = Some(
                    value()?
                        .parse()
                        .map_err(|e| format!("--serve-relay: {e}"))?,
                )
            }
            "--relay-access" => {
                let addr: SocketAddr = value()?
                    .parse()
                    .map_err(|e| format!("--relay-access: {e}"))?;
                if !addr.ip().is_loopback() {
                    return Err(format!(
                        "--relay-access: {addr} is not a loopback address; the relay's \
                         check carries no secret, so it stays on this machine"
                    ));
                }
                options.relay_access = Some(addr);
            }
            "--help" | "-h" => {
                println!("{USAGE}");
                return Ok(());
            }
            flag if flag.starts_with('-') => return Err(format!("unknown argument {flag}")),
            word => command.push(word.to_owned()),
        }
    }
    let dir = match dir {
        Some(dir) => dir,
        None => default_dir()?,
    };
    let words: Vec<&str> = command.iter().map(String::as_str).collect();
    if (!scope.is_empty() || whole.is_some()) && !matches!(words.first(), Some(&("pair" | "scope")))
    {
        return Err(
            "--app, --all-apps and --nothing go with pair phone, pair browser, pair service, \
             pair agent or scope"
                .into(),
        );
    }
    let agent = matches!(words.as_slice(), ["pair", "agent", _]);
    if person.is_some() && !agent && !matches!(words.as_slice(), ["pair", "phone" | "browser"]) {
        return Err("--person goes with pair phone, pair browser or pair agent".into());
    }
    if agent && person.is_none() {
        return Err(NO_ONE.into());
    }
    if member.is_some()
        && (person.is_none() || !matches!(words.as_slice(), ["pair", "phone" | "browser"]))
    {
        return Err("--adult and --owner go with pair phone or pair browser, and --person".into());
    }
    if role.is_some() && !matches!(words.as_slice(), ["pair", "phone" | "browser"]) {
        return Err(
            "--role goes with pair phone or pair browser; a service's or an agent's role is \
             its own"
                .into(),
        );
    }
    if let ["ticket" | "withdraw", name] = words.as_slice() {
        if name.is_empty() || name.contains(char::is_whitespace) {
            return Err(format!("{name:?} is not a ticket's name"));
        }
    }
    if origin.is_some() && words.as_slice() != ["pair", "browser"] {
        return Err("--origin goes with pair browser: a phone's app is never a web page".into());
    }
    if let ["pair", "service", name] = words.as_slice() {
        Person::new(*name).map_err(|_| {
            format!("{name:?} is not a service's name: 1 to 64 bytes of a-z, 0-9 and -")
        })?;
    }
    if let ["pair", "agent", name] = words.as_slice() {
        Person::new(*name).map_err(|_| {
            format!("{name:?} is not an agent's name: 1 to 64 bytes of a-z, 0-9 and -")
        })?;
    }
    match words.as_slice() {
        [] => serve(&dir, options).await,
        ["pair", "phone" | "browser" | "back-end"] | ["pair", "service" | "agent", _] => {
            if words[1] == "back-end" && (!scope.is_empty() || whole.is_some()) {
                return Err("--app is for a phone or a browser; a back end serves apps".into());
            }
            if words[1] != "back-end" {
                // Checked here as well, so a typo is reported before a ticket is issued.
                named(whole.as_deref(), &scope).map_err(|e| format!("the {}: {e}", words[1]))?;
            }
            let mut line = command.join(" ");
            for rule in &scope {
                line.push_str(" --app ");
                line.push_str(rule);
            }
            if let Some(whole) = &whole {
                line.push(' ');
                line.push_str(whole);
            }
            if let Some(person) = &person {
                line.push_str(" --person ");
                line.push_str(person.as_str());
            }
            if let Some(role) = role {
                line.push_str(" --role ");
                line.push_str(role.as_str());
            }
            if let Some(origin) = &origin {
                line.push_str(" --origin ");
                line.push_str(origin.as_str());
            }
            if let Some(member) = member {
                line.push(' ');
                line.push_str(member);
            }
            let ticket = ask(&dir, &line).await?;
            let ticket = ticket.trim();
            // One line, so a script or a test can read it.
            println!("{ticket}");
            if std::io::stderr().is_terminal() {
                eprintln!("{}", qr(ticket));
            }
            let id = ticket
                .parse::<kuri_link::Ticket>()
                .map(|t| t.id())
                .unwrap_or_default();
            eprintln!(
                "the ticket above, named {id}, pairs one {} with the gateway within {} minutes",
                match words[1] {
                    "phone" => "phone",
                    "browser" => "browser",
                    "service" => "service's client",
                    "agent" => "agent",
                    _ => "back end",
                },
                TICKET_TTL.as_secs() / 60,
            );
            Ok(())
        }
        ["scope", key] => {
            key.parse::<PeerId>().map_err(|e| format!("{key}: {e}"))?;
            named(whole.as_deref(), &scope)?;
            let mut line = format!("scope {key}");
            for rule in &scope {
                line.push_str(" --app ");
                line.push_str(rule);
            }
            if let Some(whole) = &whole {
                line.push(' ');
                line.push_str(whole);
            }
            print!("{}", ask(&dir, &line).await?);
            Ok(())
        }
        ["status"]
        | ["unpair", _]
        | ["ticket", _]
        | ["withdraw", _]
        | ["household"]
        | ["household", "set", _, ..] => {
            print!("{}", ask(&dir, &command.join(" ")).await?);
            Ok(())
        }
        _ => Err(USAGE.into()),
    }
}

fn default_dir() -> Result<PathBuf, String> {
    let state = match std::env::var_os("XDG_STATE_HOME").filter(|dir| !dir.is_empty()) {
        Some(state) => PathBuf::from(state),
        None => {
            let home = std::env::var_os("HOME").ok_or("no --dir, and no HOME to put it in")?;
            PathBuf::from(home).join(".local/state")
        }
    };
    Ok(state.join("kuri-link-gateway"))
}

/// Runs the gateway until it is told to stop.
async fn serve(dir: &Path, options: Options) -> Result<(), String> {
    let at = |name: &str, e: std::io::Error| format!("{}: {e}", dir.join(name).display());
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .map_err(|e| format!("{}: {e}", dir.display()))?;
    private(dir)?;
    let key = kuri_link::load_or_create_key(&dir.join("key")).map_err(|e| at("key", e))?;
    let port = keep_port(&dir.join("port"), options.port).map_err(|e| at("port", e))?;
    let household = Household::open(dir.join("household")).map_err(|e| at("household", e))?;
    let phones = Pairing::new(
        PeerSet::open(dir.join("phones"))
            .map_err(|e| at("phones", e))?
            .with_household(household),
    );
    let back_ends = PeerSet::open(dir.join("back-ends")).map_err(|e| at("back-ends", e))?;
    let gateway = Gateway::open(back_ends, dir.join("apps")).map_err(|e| at("apps", e))?;
    let control = listen(dir)?;
    let carried = Carried {
        gateway: key.public(),
        phones: phones.clone(),
        back_ends: gateway.pairing().peers().clone(),
        statements: Statements::new(key.public()),
    };
    // Served before the node binds, as the access checks below are
    // answered: the node connects to its relay at once.
    let relay = match options.serve_relay {
        None => None,
        Some(addr) => {
            let mut relay = iroh_relay::server::RelayConfig::new(addr);
            relay.access = Arc::new(carried.clone());
            let mut config = iroh_relay::server::ServerConfig::default();
            config.relay = Some(relay);
            let server = iroh_relay::server::Server::spawn(config)
                .await
                .map_err(|e| format!("--serve-relay {addr}: {e}"))?;
            Some(server)
        }
    };
    if let Some(addr) = options.relay_access {
        let listener = TcpListener::bind(addr)
            .await
            .map_err(|e| format!("--relay-access {addr}: {e}"))?;
        let carried = carried.clone();
        // Answer from now on: the relay checks the gateway's own key as soon
        // as the node connects to it, which can be before the router has
        // said whether it forwards a port.
        tokio::spawn(carried.answer(listener));
    }

    let mut builder = Node::builder()
        .secret_key(key)
        .port(port)
        .relays(if options.relays.is_empty() {
            Relays::None
        } else {
            Relays::Custom(options.relays.clone())
        })
        .port_mapping(options.port_mapping)
        .local_discovery(options.local_discovery)
        .pairing(phones.clone())
        .gateway(gateway.clone());
    if let Some(ip) = options.bind {
        builder = builder.bind_addr(SocketAddr::new(ip, port));
    }
    for addr in options.addresses {
        builder = builder.external_addr(addr);
    }
    let node = builder.bind().await.map_err(|e| e.to_string())?;
    let reach = node.reach(MAPPING_WAIT).await;
    let home = Home {
        node,
        phones,
        gateway,
        relays: options.relays,
        outside: match reach {
            Reach::Public(addr) | Reach::BehindNat(addr) => Some(addr),
            _ => None,
        },
    };

    // One line, so a script or a test can read it.
    println!("gateway {} on port {port}", home.node.id());
    let on_loopback = options.bind.is_some_and(|ip| ip.is_loopback());
    eprintln!(
        "{}",
        describe(
            &reach,
            options.port_mapping,
            !home.relays.is_empty(),
            on_loopback
        )
    );
    // A node bound to loopback does not use mDNS.
    if options.local_discovery && !on_loopback {
        eprintln!(
            "announced on this network by mDNS: devices on it can see the gateway's \
             key and addresses, and only paired ones get in"
        );
    }
    if let Some(addr) = options.relay_access {
        eprintln!(
            "the relay's access checks are answered at {addr}: it may carry the gateway \
             and the devices paired with it"
        );
    }
    if let Some(addr) = relay.as_ref().and_then(|r| r.http_addr()) {
        eprintln!(
            "serves a relay at http://{addr}, which carries the gateway and the devices \
             paired with it, each from where it lives; a web page reaches it only through \
             TLS in front of it, so give that https:// address with --relay"
        );
        if !addr.ip().is_loopback() {
            eprintln!(
                "that relay is plain HTTP and {addr} is not a loopback address: put a TLS \
                 proxy in front of it, and keep others from reaching it past the proxy"
            );
        }
    }
    if home.household().held() {
        eprintln!("no device is served until setup brings the household up to date");
    }
    eprintln!("kuri-link-gateway pair phone|back-end issues a ticket");
    logging();

    let mut terminate = signal(SignalKind::terminate()).map_err(|e| e.to_string())?;
    let closed = home.node.closed();
    tokio::pin!(closed);
    let gave_up = loop {
        tokio::select! {
            accepted = control.accept() => match accepted {
                Ok((stream, _)) => home.answer(stream).await,
                Err(e) => {
                    tracing::warn!(error = %e, "a command could not connect");
                    tokio::time::sleep(ACCEPT_RETRY).await;
                }
            },
            _ = tokio::signal::ctrl_c() => break false,
            _ = terminate.recv() => break false,
            () = &mut closed => break true,
        }
    };
    let _ = std::fs::remove_file(dir.join("control"));
    home.node.shutdown().await;
    if let Some(relay) = relay {
        let _ = relay.shutdown().await;
    }
    if gave_up {
        // It would stay unreachable; started again, it binds afresh.
        return Err(
            "the network endpoint closed by itself, as iroh does when the \
                    --bind address goes away and there is no --relay"
                .into(),
        );
    }
    Ok(())
}

/// Refuses `dir` if other users can open it: it holds the gateway's key, and
/// the socket through which `pair phone` gets a ticket into every app.
/// Creating it with mode 0700 protects only a directory created here.
fn private(dir: &Path) -> Result<(), String> {
    let mode = std::fs::metadata(dir)
        .map_err(|e| format!("{}: {e}", dir.display()))?
        .permissions()
        .mode();
    if mode & 0o077 != 0 {
        return Err(format!(
            "{} is open to other users (mode {:o}), and it holds the gateway's key \
             and the socket that issues tickets; chmod 700 it, or pick another --dir",
            dir.display(),
            mode & 0o777
        ));
    }
    Ok(())
}

/// The port in `file`, written there first when `chosen` names one or the
/// file does not exist yet.
fn keep_port(file: &Path, chosen: Option<u16>) -> std::io::Result<u16> {
    let port = match (chosen, std::fs::read_to_string(file)) {
        (Some(port), _) => port,
        (None, Ok(text)) => {
            return text
                .trim()
                .parse()
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e));
        }
        (None, Err(e)) if e.kind() == std::io::ErrorKind::NotFound => {
            // A free port, picked by the system and let go.
            std::net::UdpSocket::bind("0.0.0.0:0")?.local_addr()?.port()
        }
        (None, Err(e)) => return Err(e),
    };
    std::fs::write(file, format!("{port}\n"))?;
    Ok(port)
}

/// The socket the commands reach the gateway through, readable by its user
/// alone.
fn listen(dir: &Path) -> Result<UnixListener, String> {
    let path = dir.join("control");
    if std::os::unix::net::UnixStream::connect(&path).is_ok() {
        return Err(format!("a gateway already runs with {}", dir.display()));
    }
    // Left by a gateway that did not stop cleanly.
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
        .map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(listener)
}

/// Sends `command` to the running gateway and returns its answer.
async fn ask(dir: &Path, command: &str) -> Result<String, String> {
    let path = dir.join("control");
    let mut stream = UnixStream::connect(&path)
        .await
        .map_err(|e| format!("no gateway runs with {} ({e})", dir.display()))?;
    let io = |e: std::io::Error| format!("talking to the gateway: {e}");
    stream
        .write_all(format!("{command}\n").as_bytes())
        .await
        .map_err(io)?;
    stream.shutdown().await.map_err(io)?;
    let mut answer = String::new();
    stream.read_to_string(&mut answer).await.map_err(io)?;
    match answer.strip_prefix("error: ") {
        Some(e) => Err(e.trim_end().to_owned()),
        None => Ok(answer),
    }
}

/// The running gateway, as the commands see it.
struct Home {
    node: Node,
    phones: Pairing,
    gateway: Gateway,
    relays: Vec<RelayUrl>,
    /// The router's outside address for the gateway, if it forwards one.
    outside: Option<SocketAddr>,
}

impl Home {
    async fn answer(&self, stream: UnixStream) {
        let (read, mut write) = stream.into_split();
        let mut read = BufReader::new(read);
        let mut line = String::new();
        let answer = match tokio::time::timeout(COMMAND_WAIT, read.read_line(&mut line)).await {
            Ok(Ok(_)) => self.command(line.trim()),
            _ => Err("no command".into()),
        };
        let text = answer.unwrap_or_else(|e| format!("error: {e}\n"));
        let _ = write.write_all(text.as_bytes()).await;
    }

    fn command(&self, line: &str) -> Result<String, String> {
        let words: Vec<&str> = line.split_whitespace().collect();
        match words.as_slice() {
            ["pair", device @ ("phone" | "browser"), rest @ ..] => {
                let (scope, paired, member) = grant_of(rest, None)?;
                match (&paired, *device) {
                    (
                        PairedAs::Device {
                            origin: Some(_), ..
                        },
                        "phone",
                    ) => {
                        return Err("--origin goes with pair browser: a phone's app is never \
                                    a web page"
                            .into())
                    }
                    (
                        PairedAs::Device {
                            role: Role::Setup,
                            origin: None,
                            ..
                        },
                        "browser",
                    ) => {
                        return Err("a setup page's ticket names the page's origin, \
                                    --origin ORIGIN, so it pairs nothing opened anywhere else"
                            .into())
                    }
                    _ => {}
                }
                self.household_for(&paired, member)?;
                tracing::info!(%scope, ?paired, "issued a ticket for a {device}");
                let ticket = if *device == "phone" {
                    self.phones.issue_as(self.addr(), TICKET_TTL, scope, paired)
                } else {
                    self.phones
                        .issue_with_key_as(self.addr(), TICKET_TTL, scope, paired)
                };
                Ok(format!("{ticket}\n"))
            }
            ["pair", "service", name, rest @ ..] => {
                let name = Person::new(*name).map_err(|_| {
                    format!("{name:?} is not a service's name: 1 to 64 bytes of a-z, 0-9 and -")
                })?;
                let (scope, paired, _) = grant_of(rest, Some(name))?;
                tracing::info!(%scope, ?paired, "issued a ticket for a service's client");
                let ticket = self.phones.issue_as(self.addr(), TICKET_TTL, scope, paired);
                Ok(format!("{ticket}\n"))
            }
            ["pair", "agent", name, rest @ ..] => {
                let name = Person::new(*name).map_err(|_| {
                    format!("{name:?} is not an agent's name: 1 to 64 bytes of a-z, 0-9 and -")
                })?;
                let (scope, paired) = agent_of(name, rest)?;
                let PairedAs::Agent {
                    acts_for: person, ..
                } = &paired
                else {
                    unreachable!("agent_of makes an agent");
                };
                if let Some(why) = self.household().refuses(person) {
                    return Err(why);
                }
                // Never added by hand here: a name mistyped would become a
                // person.
                if self.household().member(person).is_none() {
                    return Err(format!(
                        "{person} is not in the household, so nothing acts for them"
                    ));
                }
                tracing::info!(%scope, ?paired, "issued a ticket for an agent");
                let ticket = self.phones.issue_as(self.addr(), TICKET_TTL, scope, paired);
                Ok(format!("{ticket}\n"))
            }
            ["pair", "back-end"] => {
                tracing::info!("issued a ticket for a back end");
                let ticket = self.gateway.pairing().issue(self.addr(), TICKET_TTL);
                Ok(format!("{ticket}\n"))
            }
            ["status"] => Ok(self.status()),
            ["household", "set", number, words @ ..] => {
                let number: u64 = number
                    .parse()
                    .map_err(|_| format!("{number:?} is not a number"))?;
                let given =
                    Given::from_words(number, words.iter().copied()).map_err(|e| e.to_string())?;
                let changed = self.household().set(given).map_err(|e| e.to_string())?;
                tracing::info!(number, changed, "setup brought the household up to date");
                Ok(format!("household {number}\n"))
            }
            ["household"] => Ok(self.household_text()),
            ["scope", key, rest @ ..] => {
                let key: PeerId = key.parse().map_err(|e| format!("{key}: {e}"))?;
                let scope = scope_of(rest)?;
                let changed =
                    self.phones
                        .peers()
                        .rescope(key, scope.clone())
                        .map_err(|e| match e.kind() {
                            std::io::ErrorKind::NotFound => {
                                format!("no phone is paired with the key {key}")
                            }
                            _ => e.to_string(),
                        })?;
                tracing::info!(phone = %key.fmt_short(), %scope, changed, "set what a phone may use");
                Ok(format!("the phone {key} may use {scope}\n"))
            }
            ["ticket", id] => {
                let pairings = [self.phones.clone(), self.gateway.pairing().clone()];
                let state = pairings
                    .iter()
                    .map(|pairing| pairing.ticket(id))
                    .find(|state| *state != TicketState::Gone)
                    .unwrap_or(TicketState::Gone);
                Ok(match state {
                    TicketState::Live => "live\n".into(),
                    TicketState::Redeeming => "redeeming\n".into(),
                    TicketState::Redeemed(key) => format!("redeemed {key}\n"),
                    TicketState::Gone => "gone\n".into(),
                })
            }
            ["withdraw", id] => {
                let withdrawn = self.phones.withdraw(id) | self.gateway.pairing().withdraw(id);
                if withdrawn {
                    tracing::info!(ticket = %id, "withdrew a ticket");
                    Ok(format!("withdrew the ticket {id}\n"))
                } else {
                    Err(format!("no ticket named {id} can still be redeemed"))
                }
            }
            ["unpair", key] => {
                let key: PeerId = key.parse().map_err(|e| format!("{key}: {e}"))?;
                let unpaired = |set: &PeerSet| set.remove(&key).map_err(|e| e.to_string());
                if unpaired(self.phones.peers())? {
                    tracing::info!(phone = %key.fmt_short(), "unpaired a phone");
                    Ok(format!("unpaired the phone {key}\n"))
                } else if unpaired(self.gateway.pairing().peers())? {
                    tracing::info!(back_end = %key.fmt_short(), "unpaired a back end");
                    Ok(format!("unpaired the back end {key}\n"))
                } else {
                    Err(format!("no phone or back end is paired with the key {key}"))
                }
            }
            _ => Err(format!("unknown command {line:?}")),
        }
    }

    fn household(&self) -> &Household {
        self.phones
            .peers()
            .household()
            .expect("the gateway's phones have a household")
    }

    /// Before a ticket for a person's device is issued: a name removed from
    /// the household is refused; `--adult` or `--owner` says it by hand,
    /// which is refused once setup gives the household; and a person a copy
    /// made by hand does not hold yet is added as a minor, whoever typed
    /// the pairing having chosen them.
    fn household_for(&self, paired: &PairedAs, member: Option<Member>) -> Result<(), String> {
        let household = self.household();
        let Some(person) = paired.person() else {
            return match member {
                Some(_) => Err("--adult and --owner go with --person".into()),
                None => Ok(()),
            };
        };
        if let Some(why) = household.refuses(person) {
            return Err(why);
        }
        let by_hand = match (member, household.source()) {
            (Some(member), _) => Some(member),
            (None, Source::Hand) if household.member(person).is_none() => Some(Member::MINOR),
            (None, _) => None,
        };
        if let Some(member) = by_hand {
            household
                .add_by_hand(person.clone(), member)
                .map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    /// The household as the copy says it, `household` words included.
    fn household_text(&self) -> String {
        let household = self.household();
        let members = household.members();
        let mut out = match household.source() {
            Source::Hand => format!("household by hand ({}):\n", members.len()),
            Source::Setup(number) if household.held() => format!(
                "household from setup at {number}, held until setup gives it again ({}):\n",
                members.len()
            ),
            Source::Setup(number) => {
                format!("household from setup at {number} ({}):\n", members.len())
            }
        };
        for (person, member) in members {
            let what = match (member.minor(), member.owner()) {
                (_, true) => "an owner",
                (true, false) => "a minor",
                (false, false) => "an adult",
            };
            out.push_str(&format!("  {person}, {what}\n"));
        }
        out
    }

    /// Where a ticket says the gateway is.
    fn addr(&self) -> PeerAddr {
        let mut addr = self.node.addr();
        if let Some(outside) = self.outside {
            addr = addr.with_addr(outside);
        }
        // The connection to a relay may not be up yet, and until it is, the
        // node does not list it.
        for relay in &self.relays {
            addr = addr.with_relay(relay.clone());
        }
        addr
    }

    fn status(&self) -> String {
        let addr = self.addr();
        let mut out = format!("gateway {}\n", addr.id);
        for socket in &addr.addrs {
            out.push_str(&format!("  address {socket}\n"));
        }
        for relay in &addr.relays {
            out.push_str(&format!("  relay {relay}\n"));
        }
        let apps = self.gateway.apps();
        out.push_str(&format!("apps ({}):\n", apps.len()));
        for app in apps {
            let state = if app.online { "served" } else { "offline" };
            out.push_str(&format!("  {} {state} by {}\n", app.name, app.owner));
        }
        out.push_str(&self.household_text());
        let peers = self.phones.peers();
        let phones = peers.entries();
        out.push_str(&format!("phones ({}):\n", phones.len()));
        for (peer, scope) in phones {
            let what = match peers.paired_as(&peer) {
                Some(PairedAs::Device {
                    role,
                    person,
                    origin,
                }) => {
                    let whose = person.map_or("no one".to_owned(), |p| p.to_string());
                    let at = origin.map_or(String::new(), |o| format!(" at {o}"));
                    format!("{whose}'s {role}{at}")
                }
                Some(PairedAs::Service(name)) => format!("the service {name}"),
                Some(PairedAs::Agent { name, acts_for }) => format!("{acts_for}'s agent {name}"),
                Some(other) => format!("{other:?}"),
                None => continue,
            };
            out.push_str(&format!("  {peer} {what}, may use {scope}\n"));
        }
        let back_ends = self.gateway.pairing().peers().peers();
        out.push_str(&format!("back ends ({}):\n", back_ends.len()));
        for peer in back_ends {
            out.push_str(&format!("  {peer}\n"));
        }
        out
    }
}

/// The scope that `whole`, one of `--all-apps` and `--nothing`, or the rules
/// of `--app` words name. One or the other is always said: a scope is never
/// what is left when nothing was named.
fn named<S: AsRef<str>>(whole: Option<&str>, rules: &[S]) -> Result<Scope, String> {
    match (whole, rules) {
        (Some("--all-apps"), []) => Ok(Scope::all()),
        (Some("--nothing"), []) => Ok(Scope::none()),
        (Some(whole), _) => Err(format!("{whole} stands alone: give it or --app, not both")),
        (None, []) => Err(
            "name what it may use: --app APP or --app APP/METHOD, repeated, --all-apps for \
             every app behind the gateway, or --nothing"
                .into(),
        ),
        (None, rules) => Scope::only(rules.iter().map(|r| r.as_ref().to_owned()))
            .map_err(|e| format!("--app: {e}")),
    }
}

/// What a `scope` line gives a phone already paired: `--app` words,
/// `--all-apps` or `--nothing`, as a `pair` line names them, and nothing
/// else.
fn scope_of(words: &[&str]) -> Result<Scope, String> {
    let mut rules = Vec::new();
    let mut whole = None;
    let mut words = words.iter();
    while let Some(word) = words.next() {
        match (*word, whole) {
            ("--all-apps" | "--nothing", None) => whole = Some(*word),
            ("--app", _) => rules.push(
                *words
                    .next()
                    .ok_or("--app names an app, or an app's method")?,
            ),
            _ => return Err("scope takes --app, --all-apps or --nothing, and no more".into()),
        }
    }
    named(whole, &rules)
}

/// What a `pair` line gives the device: its scope, named by `--app` words
/// or by `--all-apps` or `--nothing`, never by leaving them out; and what it is paired as.
/// A phone or a browser is a device with the `--role` given, a preview one
/// if none is, and `--person`'s if one is named. `service` pairs that
/// service's client, which has no person and no role of a device's.
fn grant_of(
    words: &[&str],
    service: Option<Person>,
) -> Result<(Scope, PairedAs, Option<Member>), String> {
    let mut rules = Vec::new();
    let mut whole = None;
    let mut person = None;
    let mut role = None;
    let mut origin = None;
    let mut member = None;
    let mut words = words.iter();
    while let Some(word) = words.next() {
        if matches!(*word, "--all-apps" | "--nothing") && whole.is_none() {
            whole = Some(*word);
            continue;
        }
        if matches!(*word, "--adult" | "--owner") && member.is_none() && service.is_none() {
            member = Some(if *word == "--owner" {
                Member::OWNER
            } else {
                Member::ADULT
            });
            continue;
        }
        match (*word, words.next()) {
            ("--app", Some(rule)) => rules.push(*rule),
            ("--person", Some(name)) if person.is_none() && service.is_none() => {
                person = Some(Person::new(*name).map_err(|e| e.to_string())?)
            }
            ("--role", Some(name)) if role.is_none() && service.is_none() => {
                role = Some(name.parse::<Role>().map_err(|e| e.to_string())?)
            }
            ("--origin", Some(text)) if origin.is_none() && service.is_none() => {
                origin = Some(WebOrigin::new(text).map_err(|e| e.to_string())?)
            }
            _ => return Err(format!("unexpected {word:?} after pair")),
        }
    }
    let scope = named(whole, &rules)?;
    let paired = match service {
        Some(name) => PairedAs::Service(name),
        None => PairedAs::Device {
            role: role.unwrap_or(Role::Preview),
            person,
            origin,
        },
    };
    paired.check().map_err(|e| e.to_string())?;
    Ok((scope, paired, member))
}

/// Said of an agent paired for no one.
const NO_ONE: &str = "an agent acts for a person: name them with --person";

/// What a `pair agent` line gives the agent: its scope, as a phone's is
/// named, and the `--person` it acts for.
fn agent_of(name: Person, words: &[&str]) -> Result<(Scope, PairedAs), String> {
    match grant_of(words, None)? {
        (
            scope,
            PairedAs::Device {
                role: Role::Preview,
                person,
                origin: None,
            },
            None,
        ) if !words.contains(&"--role") => {
            let acts_for = person.ok_or(NO_ONE)?;
            Ok((scope, PairedAs::Agent { name, acts_for }))
        }
        _ => Err("an agent takes --person and what it may use, and no more".into()),
    }
}

/// Whom the home's relay may carry: the gateway, the phones and back ends
/// paired with it at the moment it asks, and the temporary key of a browser
/// ticket still live; each only from where it lives (see
/// [`PairedAs::reached_from`]). The gateway and the back ends are native, so
/// never carried on a connection that names a web page's origin. And the key a
/// web page connects as when its browser keeps the paired one, which it shows
/// the paired one's statement for.
#[derive(Clone)]
struct Carried {
    gateway: PeerId,
    phones: Pairing,
    back_ends: PeerSet,
    statements: Statements,
}

impl std::fmt::Debug for Carried {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Carried")
            .field("gateway", &self.gateway.fmt_short())
            .finish_non_exhaustive()
    }
}

/// The relay the gateway serves sees each connection's `Origin` header, and
/// carries each key only from where it lives.
impl iroh_relay::server::AccessControl for Carried {
    async fn on_connect(
        &self,
        request: &iroh_relay::server::ClientRequest,
    ) -> iroh_relay::server::Access {
        use iroh_relay::server::Access;
        let Ok(key) = PeerId::from_bytes(request.endpoint_id().as_bytes()) else {
            return Access::Deny { reason: None };
        };
        let mut origins = request.headers().get_all(hyper::header::ORIGIN).iter();
        let origin = match (origins.next(), origins.next()) {
            (None, _) => None,
            // An origin that is not text is a browser's all the same, and
            // matches no origin a device is bound to.
            (Some(origin), None) => Some(origin.to_str().unwrap_or_default()),
            (Some(_), Some(_)) => return Access::Deny { reason: None },
        };
        if self.admits(&key, origin) {
            return Access::Allow;
        }
        let paired = |identity: &PeerId| self.phones.peers().relays(identity, origin);
        let spoken = request
            .auth_token()
            .map(|token| self.statements.carried(&key, &token, paired));
        let reason = match spoken {
            Some(Ok(_)) => return Access::Allow,
            // Told only to who shows a statement: an older device, or none of
            // ours, learns nothing.
            Some(Err(e)) => Some(e.to_string()),
            None => None,
        };
        tracing::debug!(key = %key.fmt_short(), ?origin, ?reason, "the relay may not carry this key");
        Access::Deny { reason }
    }
}

impl Carried {
    fn admits(&self, key: &PeerId, origin: Option<&str>) -> bool {
        let native = origin.is_none() && (*key == self.gateway || self.back_ends.contains(key));
        native || self.phones.relays(key, origin)
    }

    /// Answers the access checks of an `iroh-relay` whose `access.http.url`
    /// names `listener`.
    async fn answer(self, listener: TcpListener) {
        loop {
            let stream = match listener.accept().await {
                Ok((stream, _)) => stream,
                Err(e) => {
                    tracing::warn!(error = %e, "the relay's access check could not connect");
                    tokio::time::sleep(ACCEPT_RETRY).await;
                    continue;
                }
            };
            let carried = self.clone();
            tokio::spawn(async move {
                let service = service_fn(move |request| {
                    let answer = carried.check(&request);
                    async move { Ok::<_, Infallible>(answer) }
                });
                if let Err(e) = http1::Builder::new()
                    .timer(TokioTimer::new())
                    .header_read_timeout(COMMAND_WAIT)
                    .serve_connection(TokioIo::new(stream), service)
                    .await
                {
                    tracing::debug!(error = %e, "the relay's access check failed");
                }
            });
        }
    }

    /// The relay admits a key only on `200` with the text `true`.
    fn check(&self, request: &Request<Incoming>) -> Response<Full<Bytes>> {
        let reply = |status, admitted: bool| {
            let mut response = Response::new(Full::new(Bytes::from(admitted.to_string())));
            *response.status_mut() = status;
            response
        };
        if request.method() != Method::POST {
            return reply(StatusCode::METHOD_NOT_ALLOWED, false);
        }
        let key = KEY_HEADERS
            .iter()
            .find_map(|name| request.headers().get(*name))
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<PeerId>().ok());
        match key {
            // `iroh-relay` does not pass on the connection's `Origin`, so
            // every key is taken as a native client's: a device bound to a
            // web page's origin is never carried this way.
            Some(key) if self.admits(&key, None) => reply(StatusCode::OK, true),
            Some(key) => {
                tracing::debug!(key = %key.fmt_short(), "the relay may not carry this key");
                reply(StatusCode::OK, false)
            }
            None => reply(StatusCode::BAD_REQUEST, false),
        }
    }
}

/// Whether a phone away from home can reach the gateway, and if not, what
/// stands in the way.
fn describe(reach: &Reach, asked: bool, relayed: bool, loopback: bool) -> String {
    if relayed {
        return "reachable from outside through the relays given".into();
    }
    if loopback {
        return "reachable from this machine alone: it listens on loopback, with no \
                relay (--relay)"
            .into();
    }
    const ONLY_HERE: &str = "devices on this network can still pair and connect";
    match reach {
        Reach::Public(public) => format!("reachable from outside at {public}"),
        Reach::BehindNat(outside) => format!(
            "not reachable from outside: the router forwards {outside}, but that \
             address is not public; {ONLY_HERE}"
        ),
        Reach::Unmapped(_) if !asked => format!(
            "not reachable from outside without a relay (--relay) or a forwarded \
             port (--port-mapping); {ONLY_HERE}"
        ),
        Reach::Unmapped(why) => {
            format!("not reachable from outside: the router forwards no port ({why}); {ONLY_HERE}")
        }
        _ => format!("not reachable from outside; {ONLY_HERE}"),
    }
}

/// Logs what the gateway does, registrations and pairings among it, to
/// standard error.
fn logging() {
    use tracing_subscriber::filter::{LevelFilter, Targets};
    use tracing_subscriber::prelude::*;
    let targets = Targets::new()
        .with_target("kuri_link", LevelFilter::INFO)
        .with_target("kuri_link_gateway", LevelFilter::INFO);
    tracing_subscriber::registry()
        .with(tracing_subscriber::fmt::layer().with_writer(std::io::stderr))
        .with(targets)
        .init();
}

/// `text` as a QR code in half-height blocks, two modules to a character,
/// drawn black on white whatever the terminal's own colours are, so a camera
/// reads it the right way round.
fn qr(text: &str) -> String {
    let code = match QrCode::new(text) {
        Ok(code) => code,
        Err(e) => return format!("(no QR code: {e})"),
    };
    code.render::<Dense1x2>()
        .quiet_zone(true)
        .build()
        .lines()
        .map(|line| format!("\x1b[30;107m{line}\x1b[0m\n"))
        .collect()
}

#[cfg(test)]
mod grant_tests {
    use super::{agent_of, grant_of, scope_of};
    use kuri_link::{PairedAs, Person, Role, WebOrigin};

    #[test]
    fn a_scope_line_names_what_the_phone_may_use_and_nothing_else() {
        assert_eq!(scope_of(&["--all-apps"]).unwrap().to_string(), "all apps");
        assert_eq!(
            scope_of(&["--app", "pub/get", "--app", "dot"])
                .unwrap()
                .to_string(),
            "only dot pub/get"
        );
        assert_eq!(scope_of(&["--nothing"]).unwrap().to_string(), "nothing");
        for words in [
            &[][..],
            &["--app"][..],
            &["--nothing", "--all-apps"][..],
            &["--app", "pub", "--nothing"][..],
            &["--nothing", "--app", "pub"][..],
            &["--all-apps", "--all-apps"][..],
            &["--app", "pub", "--all-apps"][..],
            &["--app", "pub", "--role", "preview"][..],
            &["--app", "pub", "--person", "ana"][..],
            &["--app", "pub", "--owner"][..],
            &["--app", "pub", "--origin", "https://a.example"][..],
        ] {
            assert!(scope_of(words).is_err(), "{words:?}");
        }
    }

    #[test]
    fn a_pair_line_grants_only_what_it_names() {
        let ana = || Some(Person::new("ana").unwrap());
        let (scope, paired, _) = grant_of(&["--app", "pub/get"], None).unwrap();
        assert_eq!(scope.to_string(), "only pub/get");
        assert_eq!(paired, PairedAs::preview());
        let (scope, paired, _) = grant_of(&["--all-apps", "--person", "ana"], None).unwrap();
        assert_eq!(scope.to_string(), "all apps");
        let preview = PairedAs::device(Role::Preview, ana());
        assert_eq!(paired, preview);
        let (_, paired, member) =
            grant_of(&["--all-apps", "--person", "ana", "--role", "setup"], None).unwrap();
        let setup = PairedAs::device(Role::Setup, ana());
        assert_eq!(paired, setup);
        assert_eq!(member, None);
        let (_, paired, _) = grant_of(
            &[
                "--all-apps",
                "--role",
                "setup",
                "--origin",
                "HTTPS://Setup.Example/",
            ],
            None,
        )
        .unwrap();
        assert_eq!(
            paired,
            PairedAs::Device {
                role: Role::Setup,
                person: None,
                origin: Some(WebOrigin::new("https://setup.example").unwrap()),
            }
        );
        let bound_app = [
            "--all-apps",
            "--role",
            "app",
            "--origin",
            "https://a.example",
        ];
        assert!(
            grant_of(&bound_app, None).is_err(),
            "an app is never a page"
        );
        assert!(grant_of(&["--all-apps", "--origin", "setup.example"], None).is_err());
        let (_, _, member) = grant_of(&["--all-apps", "--person", "ana", "--owner"], None).unwrap();
        assert_eq!(member, Some(kuri_link::Member::OWNER));
        assert!(grant_of(&["--all-apps", "--adult", "--owner"], None).is_err());
        // A line from an older program, or a hand-typed one, that names
        // nothing is refused, never taken for every app.
        assert!(grant_of(&[], None).is_err());
        assert!(grant_of(&["--person", "ana"], None).is_err());
        assert!(grant_of(&["--app", "pub", "--all-apps"], None).is_err());
        let (scope, paired, _) = grant_of(&["--nothing", "--role", "page"], None).unwrap();
        assert!(scope.is_none() && paired == PairedAs::device(Role::Page, None));
        assert!(grant_of(&["--nothing", "--app", "pub"], None).is_err());
        assert!(grant_of(&["--nothing", "--all-apps"], None).is_err());
        assert!(grant_of(&["--app", "pub", "--role", "owner"], None).is_err());
    }

    #[test]
    fn an_agent_line_names_whom_it_acts_for_and_no_role() {
        let tinker = || Person::new("tinker").unwrap();
        let line = ["--app", "pub-build:app:page", "--person", "ana"];
        let (scope, paired) = agent_of(tinker(), &line).unwrap();
        assert_eq!(scope.to_string(), "only pub-build:app:page");
        let acts_for = Person::new("ana").unwrap();
        let name = tinker();
        assert_eq!(paired, PairedAs::Agent { name, acts_for });
        assert!(agent_of(tinker(), &line[..2]).is_err(), "for no one");
        assert!(agent_of(tinker(), &line[2..]).is_err(), "for nothing named");
        for more in [
            &["--role", "preview"][..],
            &["--role", "app"],
            &["--owner"],
            &["--origin", "https://setup.example"],
        ] {
            let words = [&line[..], more].concat();
            assert!(agent_of(tinker(), &words).is_err(), "{more:?}");
        }
    }

    #[test]
    fn a_service_line_pairs_the_service_and_no_one() {
        let setup = Person::new("setup").unwrap();
        let (_, paired, _) = grant_of(&["--app", "dot"], Some(setup.clone())).unwrap();
        assert_eq!(paired, PairedAs::Service(setup.clone()));
        for words in [
            &["--app", "dot", "--person", "ana"][..],
            &["--app", "dot", "--role", "app"][..],
            &["--app", "dot", "--owner"][..],
            &["--app", "dot", "--origin", "https://setup.example"][..],
            &[][..],
        ] {
            assert!(grant_of(words, Some(setup.clone())).is_err(), "{words:?}");
        }
    }
}

#[cfg(test)]
mod relay_tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::{Carried, Statements};
    use iroh_relay::server::{Access, AccessControl, ClientRequest};
    use kuri_link::{NodeKey, PairedAs, Pairing, PeerId, PeerSet, Role, Scope, WebOrigin};

    fn carries(carried: &Carried, key: &PeerId, origins: &[&str]) -> bool {
        let origins: Vec<&[u8]> = origins.iter().map(|o| o.as_bytes()).collect();
        carries_bytes(carried, key, &origins)
    }

    fn carries_bytes(carried: &Carried, key: &PeerId, origins: &[&[u8]]) -> bool {
        matches!(asked(carried, key, "/relay", origins), Access::Allow)
    }

    /// What the relay is told about a client that proved `key` and asked for
    /// `uri`.
    fn asked(carried: &Carried, key: &PeerId, uri: &str, origins: &[&[u8]]) -> Access {
        let mut request = hyper::Request::builder().uri(uri);
        for origin in origins {
            let value = hyper::header::HeaderValue::from_bytes(origin).unwrap();
            request = request.header(hyper::header::ORIGIN, value);
        }
        let (parts, ()) = request.body(()).unwrap().into_parts();
        let id = iroh_base::EndpointId::from_bytes(key.as_bytes()).unwrap();
        let request = ClientRequest::new(id, Default::default(), parts);
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(carried.on_connect(&request))
    }

    /// How a browser shows the relay of `to` that `transport` speaks for
    /// `identity`, for the hour from `from`.
    fn shown(identity: &NodeKey, to: &PeerId, transport: &PeerId, from: u64) -> String {
        shown_for(3600, identity, to, transport, from)
    }

    fn shown_for(
        seconds: u64,
        identity: &NodeKey,
        to: &PeerId,
        transport: &PeerId,
        from: u64,
    ) -> String {
        let times = [from.to_be_bytes(), (from + seconds).to_be_bytes()].concat();
        let signed = [
            b"kuri-link/carry/v1\0".as_slice(),
            to.as_bytes(),
            identity.public().as_bytes(),
            transport.as_bytes(),
            &times,
        ]
        .concat();
        let token = [
            [1].as_slice(),
            identity.public().as_bytes(),
            &times,
            &identity.sign(&signed),
        ]
        .concat();
        let token = data_encoding::BASE64URL_NOPAD.encode(&token);
        format!("/relay?token={token}")
    }

    /// A page whose browser keeps its key connects as another, and is carried
    /// as the paired one would be: while that is paired, and from its origin.
    #[test]
    fn the_served_relay_carries_a_key_that_speaks_for_a_paired_one() {
        let gateway = NodeKey::generate().public();
        let carried = Carried {
            gateway,
            phones: Pairing::new(PeerSet::new()),
            back_ends: PeerSet::new(),
            statements: Statements::new(gateway),
        };
        let phones = carried.phones.peers();
        let setup = NodeKey::generate();
        let bound = PairedAs::Device {
            role: Role::Setup,
            person: None,
            origin: Some(WebOrigin::new("https://setup.example").unwrap()),
        };
        phones
            .insert_as(setup.public(), Scope::all(), bound)
            .unwrap();
        let back_end = NodeKey::generate();
        carried.back_ends.insert(back_end.public()).unwrap();

        let transport = NodeKey::generate().public();
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        // The gateway may have started in the second that is running.
        let now = now.as_secs() + 1;
        let at_setup: &[&[u8]] = &[b"https://setup.example"];
        let told =
            |uri: &str, key: &PeerId, origins: &[&[u8]]| match asked(&carried, key, uri, origins) {
                Access::Allow => Ok(()),
                Access::Deny { reason } => Err(reason),
            };
        let by_setup = shown(&setup, &gateway, &transport, now);
        assert_eq!(told(&by_setup, &transport, at_setup), Ok(()));

        let refused = |uri: &str, key: &PeerId, origins: &[&[u8]], why: &str| {
            let reason = told(uri, key, origins).expect_err(why);
            let reason = reason.expect("whoever shows a statement is told");
            assert!(reason.contains(why), "{reason}");
        };
        let elsewhere: &[&[u8]] = &[b"https://evil.example"];
        refused(&by_setup, &transport, elsewhere, "not paired");
        refused(&by_setup, &transport, &[], "not paired");
        refused(&by_setup, &gateway, at_setup, "not signed");
        let other = NodeKey::generate().public();
        refused(&by_setup, &other, at_setup, "not signed");
        let to_another = shown(&setup, &other, &transport, now);
        refused(&to_another, &transport, at_setup, "not signed");
        let from_before = shown(&setup, &gateway, &transport, now - 60);
        refused(&from_before, &transport, at_setup, "clock ");
        let short = shown_for(1, &setup, &gateway, &transport, now);
        std::thread::sleep(std::time::Duration::from_secs(3));
        refused(&short, &transport, at_setup, "clock ");
        let stranger = shown(&NodeKey::generate(), &gateway, &transport, now);
        refused(&stranger, &transport, at_setup, "not paired");
        // Only devices live where a key only signs.
        let by_back_end = shown(&back_end, &gateway, &transport, now);
        refused(&by_back_end, &transport, &[], "not paired");
        // Without one it is told nothing.
        assert_eq!(told("/relay", &transport, at_setup), Err(None));

        phones.remove(&setup.public()).unwrap();
        refused(&by_setup, &transport, at_setup, "not paired");
    }

    #[test]
    fn the_served_relay_carries_each_key_from_where_it_lives() {
        let key = || NodeKey::generate().public();
        let (gateway, setup, app, page, back_end, stranger) =
            (key(), key(), key(), key(), key(), key());
        let carried = Carried {
            gateway,
            phones: Pairing::new(PeerSet::new()),
            back_ends: PeerSet::new(),
            statements: Statements::new(gateway),
        };
        let phones = carried.phones.peers();
        let bound = PairedAs::Device {
            role: Role::Setup,
            person: None,
            origin: Some(WebOrigin::new("https://setup.example").unwrap()),
        };
        phones.insert_as(setup, Scope::all(), bound).unwrap();
        phones
            .insert_as(app, Scope::all(), PairedAs::device(Role::App, None))
            .unwrap();
        phones
            .insert_as(page, Scope::all(), PairedAs::device(Role::Page, None))
            .unwrap();
        carried.back_ends.insert(back_end).unwrap();

        let native: &[&str] = &[];
        let at_setup: &[&str] = &["https://setup.example"];
        let elsewhere: &[&str] = &["https://evil.example"];
        for key in [gateway, back_end, app] {
            assert!(carries(&carried, &key, native));
            assert!(!carries(&carried, &key, at_setup), "never from a page");
        }
        assert!(carries(&carried, &setup, at_setup));
        assert!(carries(&carried, &setup, &["HTTPS://SETUP.EXAMPLE:443"]));
        assert!(!carries(&carried, &setup, native));
        assert!(!carries(&carried, &setup, elsewhere));
        assert!(
            !carries(
                &carried,
                &setup,
                &["https://setup.example", "https://setup.example"]
            ),
            "two origins are one too many"
        );
        assert!(carries(&carried, &page, elsewhere) && carries(&carried, &page, native));
        // An origin that is not text is a browser's all the same.
        let not_text: &[&[u8]] = &[b"https://setup.example\xff"];
        for key in [gateway, back_end, app, setup] {
            assert!(!carries_bytes(&carried, &key, not_text));
        }
        assert!(carries_bytes(&carried, &page, not_text));
        assert!(!carries(&carried, &stranger, native));
        assert!(!carries(&carried, &stranger, at_setup));
    }
}
