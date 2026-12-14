//! Daemons on `FakeClipboard`s talking over localhost, plus an observer: a plain network node that
//! never copies and records every clip that reaches it, which shows what each daemon sends.

use std::collections::HashSet;
use std::fs;
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::num::{NonZeroU16, NonZeroU64};
use std::path::Path;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, SystemTime};

use clipbroad_clipboard::fake::{TEXT_FORMAT, tiny_png};
use clipbroad_config::Peer;
use clipbroad_core::protocol::{self, Clip, ClipId, Hello, Message};
use clipbroad_core::{FileEntry, FileList, Png};
use clipbroad_net::pair::Ticket;
use iroh::endpoint::presets;
use iroh::{Endpoint, EndpointAddr, EndpointId, SecretKey};
use tempfile::TempDir;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::{self, Instant};

use super::*;
use crate::menu::{Gui, IconState, View};

/// Upper bound for anything a test waits on. Localhost takes milliseconds; this only stops a
/// broken test from hanging CI.
const TIMEOUT: Duration = Duration::from_secs(10);
/// How long nothing more may arrive after a clip has reached everyone, to count as "no echo".
const QUIET: Duration = Duration::from_millis(500);

/// A node before it starts: its identity and the port it will listen on.
struct Spec {
    key: IdentityKey,
    port: NonZeroU16,
}

impl Spec {
    fn new() -> Self {
        let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).expect("bind a free port");
        let port = socket.local_addr().expect("local address").port();
        Self {
            key: IdentityKey::generate().expect("random key"),
            port: NonZeroU16::new(port).expect("the OS never assigns port 0"),
        }
    }

    fn id(&self) -> EndpointId {
        SecretKey::from_bytes(&self.key.to_bytes()).public()
    }

    fn config<'a>(
        &self,
        peers: impl IntoIterator<Item = &'a Self>,
        inline_max_bytes: u64,
    ) -> Config {
        Config {
            listen_port: self.port,
            inline_max_bytes: NonZeroU64::new(inline_max_bytes).expect("non-zero"),
            mdns: false,
            peers: peers.into_iter().map(Self::peer).collect(),
            ..Config::default()
        }
    }

    fn peer(&self) -> Peer {
        Peer {
            id: self.id(),
            name: None,
            addrs: vec![(Ipv4Addr::LOCALHOST, self.port.get()).into()],
        }
    }
}

/// [`sync`] running in a task on its own fake clipboard, with its status file and file cache in
/// its own directory.
struct Daemon {
    id: EndpointId,
    clipboard: FakeClipboard,
    paths: Paths,
    status_file: PathBuf,
    cache_dir: PathBuf,
    stop: oneshot::Sender<()>,
    task: JoinHandle<Result<Exit>>,
    gui: Gui,
    /// The newest view from the menu.
    view: Mutex<View>,
    /// Deleted when the daemon is dropped.
    dir: TempDir,
}

impl Daemon {
    fn start(spec: &Spec, config: Config) -> Self {
        let clipboard = FakeClipboard::new();
        let (stop, stopped) = oneshot::channel::<()>();
        let shared: Arc<dyn Clipboard> = Arc::new(clipboard.clone());
        let key = spec.key.clone();
        let dir = tempfile::tempdir().expect("temp dir");
        let paths = Paths::beside_config(dir.path().join("config.toml"));
        let (status_file, cache_dir) = (paths.status_file(), paths.file_cache_dir.clone());
        let daemon_paths = paths.clone();
        let (menu, gui) = menu::channel();
        let task = tokio::spawn(async move {
            let paths = daemon_paths;
            let shutdown = async {
                // A dropped sender also stops the daemon.
                let _ = stopped.await;
                Ok(())
            };
            sync(shared, &config, &key, &paths, shutdown, menu, None).await
        });
        Self {
            id: spec.id(),
            clipboard,
            paths,
            status_file,
            cache_dir,
            stop,
            task,
            gui,
            view: Mutex::new(View::starting()),
            dir,
        }
    }

    /// Chooses a menu item, as a click does.
    fn click(&self, action: Action) {
        self.gui.actions.send(action).expect("the daemon runs");
    }

    /// What the menu shows now.
    fn view(&self) -> View {
        let mut view = lock(&self.view);
        while let Ok(newer) = self.gui.views.try_recv() {
            *view = newer;
        }
        view.clone()
    }

    /// The active members in its members file.
    fn saved_members(&self) -> Vec<EndpointId> {
        let members = members_of(&self.paths);
        members
            .active()
            .map(|member| EndpointId::from_bytes(member.id.as_bytes()).expect("valid key"))
            .collect()
    }

    fn connected_to(&self, other: &Self) -> bool {
        self.status().is_some_and(|status| {
            status
                .peers
                .iter()
                .any(|peer| peer.id == other.id && peer.connected)
        })
    }

    /// What `clipbroad status` would read. `None` also while the file cannot be read, as on
    /// Windows if the daemon is replacing it right now.
    fn status(&self) -> Option<DaemonStatus> {
        status::read(&self.status_file).ok().flatten()
    }

    fn text(&self) -> Option<String> {
        self.clipboard.read_text().expect("the fake never fails")
    }

    fn image(&self) -> Option<Png> {
        self.clipboard.read_image().expect("the fake never fails")
    }

    fn files(&self) -> Option<Vec<PathBuf>> {
        self.clipboard.read_files().expect("the fake never fails")
    }

    async fn stop(self) {
        assert!(!self.task.is_finished(), "daemon ended early: {self:?}");
        let _ = self.stop.send(());
        time::timeout(TIMEOUT, self.task)
            .await
            .expect("daemon stops")
            .expect("daemon does not panic")
            .expect("daemon stops cleanly");
    }
}

impl std::fmt::Debug for Daemon {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Daemon({})", self.id.fmt_short())
    }
}

/// Records `(sender, content hash)` for every clip that reaches it. Duplicates collapse, so a
/// clip delivered twice over a duplicate connection (see `clipbroad-net`) counts once.
struct Observer {
    seen: Arc<Mutex<HashSet<(EndpointId, ContentHash)>>>,
    _node: Node,
}

impl Observer {
    async fn start(spec: &Spec, daemons: &[Spec]) -> Self {
        let config = spec.config(daemons, Config::MAX_INLINE_MAX_BYTES);
        let (node, mut inbox) = Node::spawn(&spec.key, &config)
            .await
            .expect("observer starts");
        let seen = Arc::new(Mutex::new(HashSet::new()));
        let record = Arc::clone(&seen);
        tokio::spawn(async move {
            while let Some(received) = inbox.clips.recv().await {
                lock(&record).insert((received.from, received.clip.hash));
            }
        });
        Self { seen, _node: node }
    }

    /// Who sent `content` (text, or an image or files as their `ClipContent`).
    fn senders(&self, content: impl Into<ClipContent>) -> HashSet<EndpointId> {
        let hash = content.into().hash();
        lock(&self.seen)
            .iter()
            .filter(|(_, seen)| *seen == hash)
            .map(|(from, _)| *from)
            .collect()
    }
}

fn members_of(paths: &Paths) -> clipbroad_core::members::Members {
    clipbroad_config::members::load(&paths.members_file()).expect("valid members file")
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Polls `condition` until it holds or `within` passes; returns its last value.
async fn eventually(within: Duration, condition: impl Fn() -> bool) -> bool {
    let deadline = Instant::now() + within;
    while Instant::now() < deadline {
        if condition() {
            return true;
        }
        time::sleep(Duration::from_millis(10)).await;
    }
    condition()
}

/// Copies on each daemon until its copy reaches every other daemon and the observer. A clip sent
/// before a peer connects is lost, so the tests start only once every connection is up.
async fn connect_all(daemons: &[Daemon], observer: &Observer) {
    let deadline = Instant::now() + TIMEOUT;
    for (i, daemon) in daemons.iter().enumerate() {
        for attempt in 0.. {
            assert!(
                Instant::now() < deadline,
                "{daemon:?} did not reach its peers"
            );
            let text = format!("warm-up {i}.{attempt}");
            daemon.clipboard.simulate_copy_text(&text);
            let reached = || {
                daemons
                    .iter()
                    .all(|other| other.text().as_deref() == Some(&text))
                    && observer.senders(text.as_str()).contains(&daemon.id)
            };
            if eventually(Duration::from_millis(500), reached).await {
                break;
            }
        }
    }
}

#[tokio::test]
async fn copy_reaches_every_peer_once_and_is_not_echoed() {
    let specs = [Spec::new(), Spec::new(), Spec::new()];
    let observer_spec = Spec::new();
    let observer = Observer::start(&observer_spec, &specs).await;
    let daemons: Vec<Daemon> = specs
        .iter()
        .map(|spec| {
            let others = specs.iter().filter(|other| other.port != spec.port);
            let peers = others.chain([&observer_spec]);
            Daemon::start(
                spec,
                spec.config(peers, Config::DEFAULT_INLINE_MAX_BYTES.get()),
            )
        })
        .collect();
    connect_all(&daemons, &observer).await;
    let [a, _, c] = &daemons[..] else {
        unreachable!("three daemons")
    };
    let all_hold = |text: &str| daemons.iter().all(|d| d.text().as_deref() == Some(text));

    a.clipboard.simulate_copy_text("hello");
    assert!(eventually(TIMEOUT, || all_hold("hello")).await);
    // B and C wrote "hello" to their clipboards, which fired change events. Had they treated those
    // as new copies, the observer would get "hello" from them too.
    time::sleep(QUIET).await;
    assert_eq!(observer.senders("hello"), HashSet::from([a.id]));
    assert!(all_hold("hello"));

    // Any machine can copy next, and its copy wins everywhere.
    c.clipboard.simulate_copy_text("world");
    assert!(eventually(TIMEOUT, || all_hold("world")).await);
    time::sleep(QUIET).await;
    assert_eq!(observer.senders("world"), HashSet::from([c.id]));
    assert!(all_hold("world"));

    for daemon in daemons {
        daemon.stop().await;
    }
}

#[tokio::test]
async fn image_reaches_every_peer_once_and_text_wins_over_it() {
    let specs = [Spec::new(), Spec::new()];
    let observer_spec = Spec::new();
    let observer = Observer::start(&observer_spec, &specs).await;
    let daemons: Vec<Daemon> = specs
        .iter()
        .map(|spec| {
            let other = specs.iter().filter(|other| other.port != spec.port);
            let peers = other.chain([&observer_spec]);
            Daemon::start(
                spec,
                spec.config(peers, Config::DEFAULT_INLINE_MAX_BYTES.get()),
            )
        })
        .collect();
    connect_all(&daemons, &observer).await;
    let [a, b] = &daemons[..] else {
        unreachable!("two daemons")
    };

    a.clipboard.simulate_copy_image(tiny_png());
    assert!(eventually(TIMEOUT, || b.image() == Some(tiny_png())).await);
    // B wrote the image, which fired a change event; it must not send it back.
    time::sleep(QUIET).await;
    let image = ClipContent::Image(tiny_png());
    assert_eq!(observer.senders(image.clone()), HashSet::from([a.id]));
    assert_eq!(a.image(), Some(tiny_png()));

    // A copy that offers both, like spreadsheet cells: only the text is sent.
    b.clipboard
        .simulate_copy_text_and_image("cells", tiny_png());
    assert!(eventually(TIMEOUT, || a.text().as_deref() == Some("cells")).await);
    assert_eq!(a.image(), None);
    assert_eq!(observer.senders(image), HashSet::from([a.id]));

    for daemon in daemons {
        daemon.stop().await;
    }
}

/// The announced list of the files at `paths`, as the daemon that copies them builds it.
fn file_list(paths: &[PathBuf]) -> FileList {
    let offer = Offer::read(paths, &Config::default()).expect("files are readable");
    offer.expect("files can be synced").list().clone()
}

#[tokio::test]
async fn files_land_in_the_peers_cache_and_clipboard_once() {
    let specs = [Spec::new(), Spec::new()];
    let observer_spec = Spec::new();
    let observer = Observer::start(&observer_spec, &specs).await;
    let daemons: Vec<Daemon> = specs
        .iter()
        .map(|spec| {
            let other = specs.iter().filter(|other| other.port != spec.port);
            let peers = other.chain([&observer_spec]);
            Daemon::start(
                spec,
                spec.config(peers, Config::DEFAULT_INLINE_MAX_BYTES.get()),
            )
        })
        .collect();
    connect_all(&daemons, &observer).await;
    let [a, b] = &daemons[..] else {
        unreachable!("two daemons")
    };
    let source = tempfile::tempdir().expect("temp dir");
    let copied = [
        ("ñandú 🦀.txt", vec![7_u8; 3]),
        ("report.pdf", vec![1; 300_000]),
    ]
    .map(|(name, bytes)| {
        let path = source.path().join(name);
        fs::write(&path, bytes).expect("write a file to copy");
        path
    });
    // A folder in the same copy is skipped.
    let folder = source.path().join("folder");
    fs::create_dir(&folder).expect("create a folder");
    let list = file_list(&copied);

    // What a file manager does: the files, and their paths as text.
    let mut with_folder = copied.to_vec();
    with_folder.push(folder);
    a.clipboard.simulate_copy_files(with_folder);

    let landed = || b.files().is_some_and(|paths| paths.len() == 2);
    assert!(eventually(TIMEOUT, landed).await);
    let paths = b.files().expect("files on the clipboard");
    for original in &copied {
        let path = paths
            .iter()
            .find(|path| path.file_name() == original.file_name())
            .expect("every file arrives with its name");
        assert!(path.starts_with(&b.cache_dir), "{path:?} not in the cache");
        assert_eq!(fs::read(path).ok(), fs::read(original).ok());
    }
    // B put the cache paths on its clipboard, which fired a change event. Read back, the files
    // hash the same, so B must not send them back.
    time::sleep(QUIET).await;
    let files = ClipContent::Files(list);
    assert_eq!(observer.senders(files), HashSet::from([a.id]));
    let text_paths = a.text().expect("the copy offers the paths as text");
    assert_eq!(observer.senders(text_paths.as_str()), HashSet::new());
    let status = || b.status().and_then(|s| s.last_received);
    assert!(eventually(TIMEOUT, || status().is_some_and(|r| r.files == Some(2))).await);

    for daemon in daemons {
        daemon.stop().await;
    }
}

/// Two connected daemons, each also peered with the observer.
async fn two_daemons() -> (Observer, [Daemon; 2]) {
    let specs = [Spec::new(), Spec::new()];
    let observer_spec = Spec::new();
    let observer = Observer::start(&observer_spec, &specs).await;
    let daemons = specs.each_ref().map(|spec| {
        let other = specs.iter().filter(|other| other.port != spec.port);
        let peers = other.chain([&observer_spec]);
        Daemon::start(
            spec,
            spec.config(peers, Config::DEFAULT_INLINE_MAX_BYTES.get()),
        )
    });
    connect_all(&daemons, &observer).await;
    (observer, daemons)
}

/// Copies two new files on `from` and waits until `to` has them on its clipboard and has handled
/// the echo of that write (it sent nothing). Returns their cache paths on `to`.
async fn receive_files(from: &Daemon, to: &Daemon, observer: &Observer, tag: &str) -> Vec<PathBuf> {
    let source = tempfile::tempdir().expect("temp dir");
    let copied = [("a.txt", 3), ("b.bin", 200_000)].map(|(name, len)| {
        let path = source.path().join(name);
        fs::write(&path, format!("{tag} ").repeat(len)).expect("write a file to copy");
        path
    });
    let list = file_list(&copied);
    from.clipboard.simulate_copy_files(copied.to_vec());
    let landed = || {
        to.files().is_some_and(|paths| {
            paths.len() == 2 && paths.iter().all(|path| path.starts_with(&to.cache_dir))
        }) && file_list(&to.files().unwrap_or_default()) == list
    };
    assert!(eventually(TIMEOUT, landed).await);
    time::sleep(QUIET).await;
    assert_eq!(
        observer.senders(ClipContent::Files(list)),
        HashSet::from([from.id])
    );
    to.files().expect("files on the clipboard")
}

/// Replaces the bytes of `path` with as many other bytes and sets its mtime to `modified`.
fn rewrite_same_size(path: &Path, modified: SystemTime) {
    let len = fs::metadata(path).expect("cached file").len();
    let len = usize::try_from(len).expect("a small test file");
    fs::write(path, vec![b'!'; len]).expect("rewrite the cached file");
    fs::File::options()
        .write(true)
        .open(path)
        .and_then(|file| file.set_modified(modified))
        .expect("set the mtime");
}

fn modified(path: &Path) -> SystemTime {
    fs::metadata(path)
        .and_then(|meta| meta.modified())
        .expect("cached file has an mtime")
}

#[tokio::test]
async fn the_echo_of_received_files_is_not_hashed_again() {
    let (observer, [a, b]) = two_daemons().await;
    let paths = receive_files(&a, &b, &observer, "echo").await;

    // New bytes with the size and mtime it had when applied: only hashing would notice. Copying
    // the same paths again is the event the echo is, so B must skip it without reading them.
    rewrite_same_size(&paths[0], modified(&paths[0]));
    b.clipboard.simulate_copy_files(paths.clone());
    time::sleep(QUIET).await;
    let rewritten = ClipContent::Files(file_list(&paths));
    assert_eq!(observer.senders(rewritten), HashSet::new());

    a.stop().await;
    b.stop().await;
}

#[tokio::test]
async fn changed_or_other_received_files_are_hashed_and_sent() {
    let (observer, [a, b]) = two_daemons().await;
    let (seen, b_id) = (&observer, b.id);
    let sent_by_b = |paths: &[PathBuf]| {
        let list = ClipContent::Files(file_list(paths));
        move || seen.senders(list.clone()).contains(&b_id)
    };

    // A cached file that grew.
    let paths = receive_files(&a, &b, &observer, "grown").await;
    let mut file = fs::File::options()
        .append(true)
        .open(&paths[0])
        .expect("open the cached file");
    std::io::Write::write_all(&mut file, b"more").expect("append to the cached file");
    drop(file);
    b.clipboard.simulate_copy_files(paths.clone());
    assert!(eventually(TIMEOUT, sent_by_b(&paths)).await, "grown file");

    // Same size, newer mtime.
    let paths = receive_files(&a, &b, &observer, "touched").await;
    rewrite_same_size(&paths[0], modified(&paths[0]) + Duration::from_secs(2));
    b.clipboard.simulate_copy_files(paths.clone());
    assert!(eventually(TIMEOUT, sent_by_b(&paths)).await, "touched file");

    // Part of the applied files: another list.
    let paths = receive_files(&a, &b, &observer, "part").await;
    b.clipboard.simulate_copy_files(paths[..1].to_vec());
    assert!(
        eventually(TIMEOUT, sent_by_b(&paths[..1])).await,
        "part of the list"
    );

    // The same files after B sent something else: they are no longer the current clip.
    let paths = receive_files(&a, &b, &observer, "after a copy").await;
    b.clipboard.simulate_copy_text("copied on b");
    assert!(eventually(TIMEOUT, || a.text().as_deref() == Some("copied on b")).await);
    b.clipboard.simulate_copy_files(paths.clone());
    assert!(eventually(TIMEOUT, sent_by_b(&paths)).await, "after a copy");

    // The same files after B applied something else.
    let paths = receive_files(&a, &b, &observer, "after a clip").await;
    a.clipboard.simulate_copy_text("copied on a");
    assert!(eventually(TIMEOUT, || b.text().as_deref() == Some("copied on a")).await);
    b.clipboard.simulate_copy_files(paths.clone());
    assert!(eventually(TIMEOUT, sent_by_b(&paths)).await, "after a clip");

    a.stop().await;
    b.stop().await;
}

/// An iroh endpoint with `spec`'s identity that is not a clipbroad node: it speaks the protocol
/// by hand, so it can announce files and then never send them. Returns the endpoint too: the
/// connection lasts as long as it.
async fn raw_peer(spec: &Spec, daemon: &Spec) -> (Endpoint, iroh::endpoint::Connection) {
    let endpoint = Endpoint::builder(presets::Minimal)
        .secret_key(SecretKey::from_bytes(&spec.key.to_bytes()))
        .clear_ip_transports()
        .bind_addr(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
        .expect("valid bind address")
        .bind()
        .await
        .expect("raw endpoint binds");
    let addr = EndpointAddr::new(daemon.id())
        .with_ip_addr(SocketAddr::from((Ipv4Addr::LOCALHOST, daemon.port.get())));
    let conn = time::timeout(TIMEOUT, endpoint.connect(addr, clipbroad_net::ALPN))
        .await
        .expect("connect in time")
        .expect("handshake succeeds");
    (endpoint, conn)
}

async fn write(send: &mut iroh::endpoint::SendStream, message: &Message) {
    let frame = protocol::encode(message).expect("encode");
    send.write_all(&frame).await.expect("write frame");
}

#[tokio::test]
async fn a_newer_clip_cancels_the_running_download() {
    let (spec, peer) = (Spec::new(), Spec::new());
    let mut config = spec.config([&peer], Config::DEFAULT_INLINE_MAX_BYTES.get());
    // Without addresses the daemon never dials the raw peer; the raw peer dials it.
    config.peers[0].addrs.clear();
    let daemon = Daemon::start(&spec, config);
    let (_endpoint, conn) = raw_peer(&peer, &spec).await;
    let mut clips = conn.open_uni().await.expect("open stream");
    write(&mut clips, &Message::Hello(Hello::CURRENT)).await;

    let origin = NodeId::from_bytes(*peer.id().as_bytes());
    let files = FileList::new(vec![FileEntry {
        name: "never sent.bin".to_owned(),
        size: 1_000_000,
        hash: ContentHash::of(b"anything"),
    }])
    .expect("valid list");
    let at = now_ms();
    let announce = Clip::new(ClipId(1), origin, at, ClipContent::Files(files));
    write(&mut clips, &Message::Clip(announce)).await;
    // The daemon asks for the file; never answering keeps the download running.
    let (reply, _request) = time::timeout(TIMEOUT, conn.accept_bi())
        .await
        .expect("the daemon asks for the file")
        .expect("file stream");

    let newer = Clip::new(ClipId(2), origin, at + 1, ClipContent::from("newer"));
    write(&mut clips, &Message::Clip(newer)).await;

    assert!(eventually(TIMEOUT, || daemon.text().as_deref() == Some("newer")).await);
    // Dropping the download closed its stream, which tells us to stop sending.
    time::timeout(TIMEOUT, reply.stopped())
        .await
        .expect("the daemon stops the transfer")
        .expect("stream stopped, not lost");
    assert!(
        no_partial_files(&daemon.cache_dir),
        "a temporary file was left"
    );
    assert_eq!(daemon.files(), None);
    daemon.stop().await;
}

/// Whether no file under `dir` is a transfer's temporary file.
fn no_partial_files(dir: &Path) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return true;
    };
    entries.flatten().all(|entry| {
        let path = entry.path();
        if path.is_dir() {
            no_partial_files(&path)
        } else {
            !path.to_string_lossy().ends_with(".part")
        }
    })
}

#[tokio::test]
async fn skips_what_it_cannot_send_and_keeps_running() {
    let spec = Spec::new();
    let observer_spec = Spec::new();
    let observer = Observer::start(&observer_spec, std::slice::from_ref(&spec)).await;
    let daemon = Daemon::start(&spec, spec.config([&observer_spec], 16));
    connect_all(std::slice::from_ref(&daemon), &observer).await;

    let too_large = "x".repeat(17);
    // A non-PNG image is not read at all.
    daemon
        .clipboard
        .simulate_copy(None, vec!["image/jpeg".to_owned()]);
    daemon.clipboard.simulate_copy_text(&too_large);
    // The PNG is 70 bytes.
    daemon.clipboard.simulate_copy_image(tiny_png());
    daemon.clipboard.simulate_clear();
    daemon
        .clipboard
        .simulate_copy(Some("no formats".to_owned()), Vec::new());
    daemon.clipboard.simulate_copy_text("small");

    // The daemon handles changes in order, so once "small" arrives the others were handled.
    assert!(eventually(TIMEOUT, || observer.senders("small").contains(&daemon.id)).await);
    assert_eq!(observer.senders(too_large.as_str()), HashSet::new());
    assert_eq!(
        observer.senders(ClipContent::Image(tiny_png())),
        HashSet::new()
    );
    assert_eq!(observer.senders("no formats"), HashSet::new());
    daemon.stop().await;
}

#[tokio::test]
async fn never_sends_sensitive_content() {
    let spec = Spec::new();
    let observer_spec = Spec::new();
    let observer = Observer::start(&observer_spec, std::slice::from_ref(&spec)).await;
    let daemon = Daemon::start(
        &spec,
        spec.config([&observer_spec], Config::DEFAULT_INLINE_MAX_BYTES.get()),
    );
    connect_all(std::slice::from_ref(&daemon), &observer).await;

    // What KeePassXC offers on Linux: the text plus the password manager hint.
    daemon.clipboard.simulate_copy(
        Some("hunter2".to_owned()),
        vec![
            TEXT_FORMAT.to_owned(),
            "x-kde-passwordManagerHint".to_owned(),
        ],
    );
    daemon.clipboard.simulate_copy_text("after the password");

    // The daemon handles changes in order, so once the next copy arrives the secret was handled.
    let next_arrived = || observer.senders("after the password").contains(&daemon.id);
    assert!(eventually(TIMEOUT, next_arrived).await);
    assert_eq!(observer.senders("hunter2"), HashSet::new());
    daemon.stop().await;
}

#[tokio::test]
async fn runs_without_peers() {
    let spec = Spec::new();
    let daemon = Daemon::start(
        &spec,
        spec.config([], Config::DEFAULT_INLINE_MAX_BYTES.get()),
    );
    daemon.clipboard.simulate_copy_text("nobody listens");
    time::sleep(QUIET).await;
    daemon.stop().await;
}

#[tokio::test]
async fn status_file_follows_peers_and_clips() {
    let (a, b) = (Spec::new(), Spec::new());
    let inline_max_bytes = Config::DEFAULT_INLINE_MAX_BYTES.get();
    let daemon_a = Daemon::start(&a, a.config([&b], inline_max_bytes));
    let daemon_b = Daemon::start(&b, b.config([&a], inline_max_bytes));
    let peer_connected = |daemon: &Daemon| {
        daemon
            .status()
            .is_some_and(|status| status.peers.iter().all(|peer| peer.connected))
    };
    assert!(
        eventually(TIMEOUT, || peer_connected(&daemon_a)
            && peer_connected(&daemon_b))
        .await
    );

    daemon_a.clipboard.simulate_copy_text("hello");
    let hash = short_hash(ContentHash::of(b"hello"));
    let sent = || daemon_a.status().and_then(|s| s.last_sent);
    let received = || daemon_b.status().and_then(|s| s.last_received);
    assert!(eventually(TIMEOUT, || sent().is_some() && received().is_some()).await);
    let (sent, received) = (sent().expect("sent"), received().expect("received"));
    assert_eq!((sent.size, &sent.hash, sent.from), (5, &hash, None));
    assert_eq!(
        (received.size, &received.hash, received.from),
        (5, &hash, Some(a.id()))
    );

    let shown = status::render(daemon_a.status().as_ref(), now_ms());
    let expected = [
        "daemon         running (pid ".to_owned(),
        format!("version        {}\n", crate::update::VERSION),
        format!("node id        {}\n", a.id()),
        "peers          1 of 1 connected\n".to_owned(),
        format!("connected via 127.0.0.1:{}\n", b.port),
        format!(", text, 5 bytes, hash {hash}\n"),
    ];
    for line in expected {
        assert!(shown.contains(&line), "{line:?} missing in:\n{shown}");
    }

    daemon_b.stop().await;
    assert!(eventually(TIMEOUT, || !peer_connected(&daemon_a)).await);
    let status_file = daemon_a.status_file.clone();
    daemon_a.stop().await;
    // A daemon that stops removes its file.
    assert!(!status_file.exists());
}

/// What `clipbroad pair` does when the daemon runs: asks it over the control channel. Hosting
/// passes the ticket, pointed at `spec`'s localhost address, to `ticket`.
async fn pair_through(
    daemon: &Daemon,
    ticket: Option<&Ticket>,
    host_spec: &Spec,
    shown: impl FnOnce(Ticket),
) -> Result<crate::pair::Paired> {
    let stream = crate::control::connect(&daemon.paths)
        .await
        .expect("no error")
        .expect("the daemon listens");
    crate::pair::through(stream, ticket, |ticket| {
        let mut local = ticket.clone();
        local.addrs = vec![(Ipv4Addr::LOCALHOST, host_spec.port.get()).into()];
        shown(local);
    })
    .await
}

#[tokio::test]
async fn running_daemons_pair_and_sync_without_restarting() {
    let (spec_a, spec_b) = (Spec::new(), Spec::new());
    let no_peers = |spec: &Spec| spec.config([], Config::DEFAULT_INLINE_MAX_BYTES.get());
    let a = Daemon::start(&spec_a, no_peers(&spec_a));
    let b = Daemon::start(&spec_b, no_peers(&spec_b));
    // The control channel opens before the first status file.
    assert!(eventually(TIMEOUT, || a.status().is_some() && b.status().is_some()).await);

    // A `clipbroad pair` that quits while it waits leaves nobody waiting on the daemon.
    let (ticket_tx, ticket_rx) = oneshot::channel();
    let quitter = pair_through(&a, None, &spec_a, |ticket| {
        let _ = ticket_tx.send(ticket);
    });
    let old_ticket = tokio::select! {
        result = quitter => panic!("pairing ended on its own: {result:?}"),
        ticket = ticket_rx => ticket.expect("a shows a ticket"),
    };
    // Until the daemon notices, it refuses others as busy. Then the old ticket only reaches a
    // itself, which tells it apart.
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let error = pair_through(&a, Some(&old_ticket), &spec_a, drop)
            .await
            .expect_err("nobody hosts it")
            .to_string();
        if !error.contains("already running") {
            assert!(error.contains("belongs to this machine"), "{error}");
            break;
        }
        assert!(Instant::now() < deadline, "the daemon still waits");
        time::sleep(Duration::from_millis(10)).await;
    }

    let (ticket_tx, ticket_rx) = oneshot::channel();
    let hosting = pair_through(&a, None, &spec_a, |ticket| {
        ticket_tx.send(ticket).expect("the test waits");
    });
    let joining = async {
        let ticket = ticket_rx.await.expect("a shows a ticket");
        // One `clipbroad pair` at a time.
        let busy = pair_through(&a, Some(&ticket), &spec_a, drop).await;
        assert!(
            busy.as_ref()
                .is_err_and(|e| e.to_string().contains("already running")),
            "{busy:?}"
        );
        pair_through(&b, Some(&ticket), &spec_a, drop).await
    };
    let (b_as_seen, a_as_seen) = tokio::join!(hosting, joining);
    let (b_as_seen, a_as_seen) = (b_as_seen.expect("a pairs"), a_as_seen.expect("b pairs"));
    assert_eq!((b_as_seen.id, b_as_seen.added), (b.id, true));
    assert_eq!((a_as_seen.id, a_as_seen.added), (a.id, true));
    for (daemon, other) in [(&a, &b), (&b, &a)] {
        assert_eq!(
            daemon.saved_members(),
            [other.id],
            "{daemon:?} saved the other one"
        );
    }

    // Without restarting either daemon. A clip sent before the connection is up is lost, so
    // wait for it first, as `clipbroad status` shows it.
    assert!(eventually(TIMEOUT, || a.connected_to(&b) && b.connected_to(&a)).await);
    a.clipboard.simulate_copy_text("from a");
    assert!(eventually(TIMEOUT, || b.text().as_deref() == Some("from a")).await);
    b.clipboard.simulate_copy_text("from b");
    assert!(eventually(TIMEOUT, || a.text().as_deref() == Some("from b")).await);
    a.stop().await;
    b.stop().await;
}

/// `ticket`, pointed at `spec`'s localhost address.
fn local_ticket(ticket: &str, spec: &Spec) -> String {
    let mut ticket: Ticket = ticket.parse().expect("a valid ticket");
    ticket.addrs = vec![(Ipv4Addr::LOCALHOST, spec.port.get()).into()];
    ticket.to_string()
}

#[tokio::test]
async fn menu_pairs_two_daemons_through_the_clipboard_and_never_sends_the_ticket() {
    let (spec_a, spec_b, observer_spec) = (Spec::new(), Spec::new(), Spec::new());
    let observer = Observer::start(&observer_spec, std::slice::from_ref(&spec_a)).await;
    let max = Config::DEFAULT_INLINE_MAX_BYTES.get();
    let a = Daemon::start(&spec_a, spec_a.config([&observer_spec], max));
    let b = Daemon::start(&spec_b, spec_b.config([], max));
    connect_all(std::slice::from_ref(&a), &observer).await;

    a.click(Action::Pair);
    let holds_ticket = || a.text().is_some_and(|text| text.parse::<Ticket>().is_ok());
    assert!(eventually(TIMEOUT, holds_ticket).await);
    let copied = a.text().expect("the ticket is on the clipboard");
    assert!(eventually(TIMEOUT, || a.view().activity.contains("Ticket copied")).await);
    assert!(!a.view().can_pair, "one pairing at a time");

    // What the person does by hand: moves the ticket to the other machine and copies it there.
    b.clipboard
        .simulate_copy_text(local_ticket(&copied, &spec_a));
    b.click(Action::PairCopied);
    assert!(eventually(TIMEOUT, || a.connected_to(&b) && b.connected_to(&a)).await);
    let paired = |daemon: &Daemon| daemon.view().activity.starts_with("Paired with ");
    assert!(eventually(TIMEOUT, || paired(&a) && paired(&b)).await);
    assert!(eventually(TIMEOUT, || a.view().can_pair && b.view().can_pair).await);
    assert_eq!(a.view().status, "2 of 2 machines connected");
    assert_eq!(a.view().icon, IconState::Connected);
    assert!(a.saved_members().contains(&b.id), "a saved b");

    // Changes are handled in order, so once this one arrives the ticket was handled.
    a.clipboard.simulate_copy_text("after the ticket");
    let next_arrived = || observer.senders("after the ticket").contains(&a.id);
    assert!(eventually(TIMEOUT, next_arrived).await);
    assert_eq!(observer.senders(copied.as_str()), HashSet::new());
    assert!(eventually(TIMEOUT, || b.text().as_deref() == Some("after the ticket")).await);
    a.stop().await;
    b.stop().await;
}

#[tokio::test]
async fn menu_says_when_the_clipboard_holds_no_ticket() {
    let spec = Spec::new();
    let daemon = Daemon::start(
        &spec,
        spec.config([], Config::DEFAULT_INLINE_MAX_BYTES.get()),
    );
    daemon.clipboard.simulate_copy_text("not a ticket");
    daemon.click(Action::PairCopied);
    let refused = || {
        daemon
            .view()
            .activity
            .contains("the clipboard holds no pairing ticket")
    };
    assert!(eventually(TIMEOUT, refused).await);
    assert!(daemon.view().can_pair);
    daemon.stop().await;
}

#[tokio::test]
async fn pause_stops_both_directions_and_sends_nothing_later() {
    let (spec_a, spec_b, observer_spec) = (Spec::new(), Spec::new(), Spec::new());
    let observer = Observer::start(&observer_spec, std::slice::from_ref(&spec_a)).await;
    let max = Config::DEFAULT_INLINE_MAX_BYTES.get();
    let a = Daemon::start(&spec_a, spec_a.config([&spec_b, &observer_spec], max));
    let b = Daemon::start(&spec_b, spec_b.config([&spec_a], max));
    connect_all(std::slice::from_ref(&a), &observer).await;
    assert!(eventually(TIMEOUT, || a.connected_to(&b) && b.connected_to(&a)).await);

    a.click(Action::TogglePause);
    assert!(eventually(TIMEOUT, || a.view().paused).await);
    assert_eq!(a.view().icon, IconState::Paused);
    assert!(eventually(TIMEOUT, || a.status().is_some_and(|s| s.paused)).await);

    a.clipboard.simulate_copy_text("private");
    b.clipboard.simulate_copy_text("from b during the pause");
    time::sleep(QUIET).await;
    assert_eq!(a.text().as_deref(), Some("private"), "nothing was applied");
    assert_eq!(
        b.text().as_deref(),
        Some("from b during the pause"),
        "nothing was sent"
    );

    a.click(Action::TogglePause);
    assert!(
        eventually(TIMEOUT, || !a.view().paused
            && a.view().icon == IconState::Connected)
        .await
    );
    b.clipboard.simulate_copy_text("from b after");
    assert!(eventually(TIMEOUT, || a.text().as_deref() == Some("from b after")).await);
    a.clipboard.simulate_copy_text("from a after");
    assert!(eventually(TIMEOUT, || b.text().as_deref() == Some("from a after")).await);
    let next_arrived = || observer.senders("from a after").contains(&a.id);
    assert!(eventually(TIMEOUT, next_arrived).await);
    assert_eq!(observer.senders("private"), HashSet::new());
    a.stop().await;
    b.stop().await;
}

/// Waits for a daemon asked to stop, checks that it cleaned up and returns how it ended.
async fn stopped_cleanly(daemon: Daemon) -> Exit {
    let exit = time::timeout(TIMEOUT, daemon.task)
        .await
        .expect("daemon stops")
        .expect("daemon does not panic")
        .expect("daemon stops cleanly");
    assert!(!daemon.status_file.exists(), "the status file is gone");
    exit
}

#[tokio::test]
async fn menu_quit_stops_the_daemon() {
    let spec = Spec::new();
    let daemon = Daemon::start(
        &spec,
        spec.config([], Config::DEFAULT_INLINE_MAX_BYTES.get()),
    );
    assert!(eventually(TIMEOUT, || daemon.status().is_some()).await);
    daemon.click(Action::Quit);
    assert_eq!(stopped_cleanly(daemon).await, Exit::Quit);
}

#[tokio::test]
async fn quit_request_stops_the_daemon() {
    let spec = Spec::new();
    let daemon = Daemon::start(
        &spec,
        spec.config([], Config::DEFAULT_INLINE_MAX_BYTES.get()),
    );
    assert!(eventually(TIMEOUT, || daemon.status().is_some()).await);
    assert!(crate::control::quit(&daemon.paths).await, "it agrees");
    assert_eq!(stopped_cleanly(daemon).await, Exit::Quit);
}

#[tokio::test]
async fn control_channel_asks_the_daemon_to_restart() {
    let spec = Spec::new();
    let daemon = Daemon::start(
        &spec,
        spec.config([], Config::DEFAULT_INLINE_MAX_BYTES.get()),
    );
    assert!(eventually(TIMEOUT, || daemon.status().is_some()).await);
    assert_eq!(
        crate::control::restart(&daemon.paths).await,
        crate::control::Asked::Agreed
    );
    assert_eq!(stopped_cleanly(daemon).await, Exit::Restart);
}

#[tokio::test]
async fn the_update_item_says_so_without_an_updater() {
    let spec = Spec::new();
    let daemon = Daemon::start(
        &spec,
        spec.config([], Config::DEFAULT_INLINE_MAX_BYTES.get()),
    );
    assert!(eventually(TIMEOUT, || daemon.status().is_some()).await);
    assert!(eventually(TIMEOUT, || daemon.view().update.enabled).await);
    daemon.click(Action::Update);
    assert!(
        eventually(TIMEOUT, || daemon.view().activity.contains("not available")).await,
        "{:?}",
        daemon.view()
    );
    daemon.stop().await;
}

/// What `clipbroad remove` does when the daemon runs.
async fn remove_through(daemon: &Daemon, machine: &str) -> Result<String> {
    use crate::control::{Reply, Request};
    let mut stream = crate::control::connect(&daemon.paths)
        .await?
        .context("the daemon listens")?;
    crate::control::write(&mut stream, &Request::Remove(machine.to_owned())).await?;
    match crate::control::read(&mut stream).await? {
        Reply::Removed(label) => Ok(label),
        Reply::Failed(error) => Err(anyhow!(error)),
        other => Err(anyhow!("unexpected reply {other:?}")),
    }
}

/// The feature in one test: c pairs with a only, syncs with b too, and a removal on b takes it
/// out of a as well.
#[tokio::test]
async fn pairing_with_one_member_joins_the_whole_mesh_and_removal_spreads() {
    let (spec_a, spec_b, spec_c) = (Spec::new(), Spec::new(), Spec::new());
    let max = Config::DEFAULT_INLINE_MAX_BYTES.get();
    // a and b are paired already (through their config files); c knows nobody.
    let a = Daemon::start(&spec_a, spec_a.config([&spec_b], max));
    let b = Daemon::start(&spec_b, spec_b.config([&spec_a], max));
    let c = Daemon::start(&spec_c, spec_c.config([], max));
    assert!(eventually(TIMEOUT, || a.connected_to(&b) && c.status().is_some()).await);

    // c pairs with a, and only with a.
    let (ticket_tx, ticket_rx) = oneshot::channel();
    let hosting = pair_through(&a, None, &spec_a, |ticket| {
        ticket_tx.send(ticket).expect("the test waits");
    });
    let joining = async {
        let ticket = ticket_rx.await.expect("a shows a ticket");
        pair_through(&c, Some(&ticket), &spec_a, drop).await
    };
    let (c_as_seen, a_as_seen) = tokio::join!(hosting, joining);
    assert_eq!(c_as_seen.expect("a pairs").id, c.id);
    assert_eq!(a_as_seen.expect("c pairs").id, a.id);

    // a tells b about c and c about b, so b and c connect and sync.
    assert!(eventually(TIMEOUT, || b.connected_to(&c) && c.connected_to(&b)).await);
    c.clipboard.simulate_copy_text("from c");
    assert!(eventually(TIMEOUT, || b.text().as_deref() == Some("from c")).await);
    b.clipboard.simulate_copy_text("from b");
    assert!(eventually(TIMEOUT, || c.text().as_deref() == Some("from b")).await);
    assert!(b.saved_members().contains(&c.id));
    assert!(c.saved_members().contains(&b.id));
    // `clipbroad status` on b tells that a added c.
    let c_on_b = b
        .status()
        .and_then(|status| status.peers.into_iter().find(|peer| peer.id == c.id))
        .expect("b lists c");
    assert_eq!(c_on_b.added_by, Some(a.id));

    // Removed on b: a hears of it too, and both drop c.
    let err = remove_through(&b, "no such machine")
        .await
        .expect_err("unknown");
    assert!(err.to_string().contains("no machine named"), "{err:#}");
    let prefix = &c.id.to_string()[..16];
    let removed = remove_through(&b, prefix).await.expect("removed");
    assert!(removed.contains(&c.id.to_string()[..10]), "{removed}");
    let gone = |daemon: &Daemon| {
        !daemon.saved_members().contains(&c.id)
            && daemon
                .status()
                .is_some_and(|status| status.peers.iter().all(|peer| peer.id != c.id))
    };
    assert!(eventually(TIMEOUT, || gone(&a) && gone(&b)).await);
    assert!(eventually(TIMEOUT, || !c.connected_to(&a) && !c.connected_to(&b)).await);

    // c keeps dialing, and is turned away: a copy on a reaches b only.
    a.clipboard.simulate_copy_text("after the removal");
    assert!(eventually(TIMEOUT, || b.text().as_deref() == Some("after the removal")).await);
    time::sleep(QUIET).await;
    assert_eq!(c.text().as_deref(), Some("from b"));
    assert!(!c.connected_to(&a) && !c.connected_to(&b));
    a.stop().await;
    b.stop().await;
    c.stop().await;
}

#[tokio::test]
async fn menu_removes_a_member() {
    let (spec_a, spec_b) = (Spec::new(), Spec::new());
    let max = Config::DEFAULT_INLINE_MAX_BYTES.get();
    let a = Daemon::start(&spec_a, spec_a.config([&spec_b], max));
    let b = Daemon::start(&spec_b, spec_b.config([&spec_a], max));
    assert!(eventually(TIMEOUT, || a.connected_to(&b) && b.connected_to(&a)).await);
    let listed = |daemon: &Daemon| daemon.view().members.iter().any(|m| m.id == spec_b.id());
    assert!(eventually(TIMEOUT, || listed(&a)).await);

    a.click(Action::Remove(b.id));
    let removed = || a.view().activity.starts_with("Removed ") && !listed(&a);
    assert!(eventually(TIMEOUT, removed).await, "{:?}", a.view());
    assert!(!a.saved_members().contains(&b.id));
    assert!(eventually(TIMEOUT, || !b.connected_to(&a)).await);

    // A second click, from a menu that has not redrawn yet, only says why nothing happened.
    a.click(Action::Remove(b.id));
    let failed = || a.view().activity.contains("not a member anymore");
    assert!(eventually(TIMEOUT, failed).await, "{:?}", a.view());
    a.stop().await;
    b.stop().await;
}

/// Waits until `daemon` ends by itself and returns how, with its directory, which still exists.
async fn ended(daemon: Daemon) -> (Exit, TempDir) {
    let exit = time::timeout(TIMEOUT, daemon.task)
        .await
        .expect("daemon ends")
        .expect("daemon does not panic")
        .expect("daemon ends cleanly");
    (exit, daemon.dir)
}

#[tokio::test]
async fn reset_restarts_without_identity_members_or_config_peers() {
    let (spec_a, spec_b) = (Spec::new(), Spec::new());
    let max = Config::DEFAULT_INLINE_MAX_BYTES.get();
    for through_control in [false, true] {
        let a = Daemon::start(&spec_a, spec_a.config([&spec_b], max));
        assert!(eventually(TIMEOUT, || a.status().is_some()).await);
        // The tests hand the key over in memory; a real daemon has it on disk.
        IdentityKey::load_or_generate(&a.paths.secret_key_file).expect("key file");
        assert!(a.paths.members_file().exists());
        // The tests hand the config over in memory too; pairing wrote this before 0.4.0.
        let config = format!("[[peers]]\nid = \"{}\"\n", spec_b.id());
        std::fs::write(&a.paths.config_file, config).expect("config file");

        if through_control {
            use crate::control::{Reply, Request};
            let mut stream = crate::control::connect(&a.paths)
                .await
                .expect("no error")
                .expect("the daemon listens");
            crate::control::write(&mut stream, &Request::Reset)
                .await
                .expect("sent");
            let reply: Reply = crate::control::read(&mut stream).await.expect("answer");
            assert!(matches!(reply, Reply::Quitting), "{reply:?}");
        } else {
            a.click(Action::Reset);
        }
        let paths = a.paths.clone();
        let (exit, dir) = ended(a).await;
        assert_eq!(exit, Exit::Restart);
        assert!(dir.path().exists());
        assert!(!paths.secret_key_file.exists(), "identity deleted");
        assert!(!paths.members_file().exists(), "members deleted");
        let config = Config::load_or_default(&paths.config_file).expect("valid");
        assert_eq!(config.peers, [], "config peers deleted");
    }
}
