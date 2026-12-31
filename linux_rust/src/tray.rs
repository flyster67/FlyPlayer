#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayCommand {
    ToggleShowHide,
    PlayPause,
    Next,
    Quit,
    #[cfg(any(windows, target_os = "linux"))]
    HostLost,
}

pub fn should_hide(enabled: bool, available: bool) -> bool {
    enabled && available
}

pub struct TrayHandle {
    #[cfg(any(windows, target_os = "linux"))]
    worker: Option<imp::Worker>,
}

impl TrayHandle {
    pub fn new_disabled() -> Self {
        Self {
            #[cfg(any(windows, target_os = "linux"))]
            worker: None,
        }
    }

    pub fn set_enabled<F>(&mut self, enabled: bool, on_cmd: F)
    where
        F: Fn(TrayCommand) + Send + Sync + 'static,
    {
        #[cfg(any(windows, target_os = "linux"))]
        if enabled {
            #[cfg(target_os = "linux")]
            if self.worker.as_ref().is_some_and(imp::Worker::finished) {
                self.shutdown();
            }
            if self.worker.is_none() {
                self.worker = imp::Worker::start(Box::new(on_cmd));
            }
        } else {
            self.shutdown();
        }
        #[cfg(not(any(windows, target_os = "linux")))]
        let _ = (enabled, on_cmd);
    }

    pub fn update_state(&self, visible: bool, is_playing: bool) {
        #[cfg(any(windows, target_os = "linux"))]
        if let Some(worker) = &self.worker {
            worker.update(visible, is_playing);
        }
        #[cfg(not(any(windows, target_os = "linux")))]
        let _ = (visible, is_playing);
    }

    pub fn is_available(&self) -> bool {
        #[cfg(any(windows, target_os = "linux"))]
        return self.worker.as_ref().is_some_and(imp::Worker::available);
        #[cfg(not(any(windows, target_os = "linux")))]
        false
    }

    pub fn shutdown(&mut self) {
        #[cfg(any(windows, target_os = "linux"))]
        if let Some(mut worker) = self.worker.take() {
            worker.shutdown();
        }
    }
}

impl Drop for TrayHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(any(windows, target_os = "linux"))]
type Callback = Box<dyn Fn(TrayCommand) + Send + Sync>;

#[cfg(target_os = "linux")]
mod imp {
    use super::{Callback, TrayCommand};
    use crate::mpris::imp::{
        connect_session_bus, dictionary, text, Bus, Message, Ready, Shared, Value, WakePipe,
    };
    use std::io;
    use std::os::unix::net::UnixStream;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::thread::{self, JoinHandle};

    const SNI: &str = "org.kde.StatusNotifierItem";
    const WATCHER: &str = "org.kde.StatusNotifierWatcher";
    const MENU: &str = "com.canonical.dbusmenu";
    const PROPS: &str = "org.freedesktop.DBus.Properties";

    struct State {
        available: AtomicBool,
        visible: AtomicBool,
        playing: AtomicBool,
        transport: Shared,
    }

    pub(super) struct Worker {
        state: Arc<State>,
        wake: Arc<WakePipe>,
        thread: Option<JoinHandle<()>>,
    }

    impl Worker {
        pub(super) fn start(on_cmd: Callback) -> Option<Self> {
            Self::spawn(on_cmd, connect_session_bus)
        }

        fn spawn<C>(on_cmd: Callback, connect: C) -> Option<Self>
        where
            C: FnOnce() -> io::Result<UnixStream> + Send + 'static,
        {
            let state = Arc::new(State {
                available: AtomicBool::new(false),
                visible: AtomicBool::new(true),
                playing: AtomicBool::new(false),
                transport: Shared::for_tray(),
            });
            let wake = Arc::new(WakePipe::new().ok()?);
            let worker_state = state.clone();
            let worker_wake = wake.clone();
            let thread = thread::Builder::new()
                .name("tray".into())
                .stack_size(128 * 1024)
                .spawn(move || {
                    let _ = connect()
                        .and_then(|stream| run(stream, &worker_state, &worker_wake, &on_cmd));
                    let was_available = worker_state.available.swap(false, Ordering::AcqRel);
                    if was_available && !worker_state.transport.stopped.load(Ordering::Acquire) {
                        on_cmd(TrayCommand::HostLost);
                    }
                })
                .ok()?;
            Some(Self {
                state,
                wake,
                thread: Some(thread),
            })
        }

        pub(super) fn available(&self) -> bool {
            self.state.available.load(Ordering::Acquire)
        }

        pub(super) fn finished(&self) -> bool {
            self.thread
                .as_ref()
                .is_none_or(|thread| thread.is_finished())
        }

        pub(super) fn update(&self, visible: bool, playing: bool) {
            let changed = self.state.visible.swap(visible, Ordering::Relaxed) != visible;
            let changed =
                (self.state.playing.swap(playing, Ordering::Relaxed) != playing) || changed;
            if changed && self.available() {
                self.wake.signal();
            }
        }

        pub(super) fn shutdown(&mut self) {
            self.state.transport.stopped.store(true, Ordering::Release);
            self.wake.signal();
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
            self.state.available.store(false, Ordering::Release);
        }
    }

    fn watcher_present(reply: &Message) -> bool {
        reply.kind == 2 && matches!(reply.body.as_slice(), [Value::Bool(true)])
    }

    fn run(
        stream: UnixStream,
        state: &State,
        wake: &WakePipe,
        on_cmd: &Callback,
    ) -> io::Result<()> {
        let mut bus = Bus::new(stream, wake, &state.transport)?;
        bus.authenticate()?;
        bus.call_bus("Hello", &[])?;
        if !watcher_present(&bus.call_bus("NameHasOwner", &[text(WATCHER)])?) {
            return Ok(());
        }
        bus.call_bus("AddMatch", &[text("type='signal',interface='org.freedesktop.DBus',member='NameOwnerChanged',arg0='org.kde.StatusNotifierWatcher'")])?;
        bus.call_bus("AddMatch", &[text("type='signal',sender='org.kde.StatusNotifierWatcher',path='/StatusNotifierWatcher'")])?;
        let host = bus.call(
            WATCHER,
            "/StatusNotifierWatcher",
            PROPS,
            "Get",
            &[text(WATCHER), text("IsStatusNotifierHostRegistered")],
        )?;
        if !matches!(host.body.as_slice(), [Value::Variant(value)] if **value == Value::Bool(true))
        {
            return Ok(());
        }
        let name = format!("org.kde.StatusNotifierItem-{}-1", std::process::id());
        let reply = bus.call_bus("RequestName", &[text(&name), Value::U32(4)])?;
        if !matches!(reply.body.as_slice(), [Value::U32(1 | 4)]) {
            return Ok(());
        }
        let pixmap = pixmap()?;
        let registration = bus.send(
            1,
            &[
                (1, Value::Path("/StatusNotifierWatcher".into())),
                (2, text(WATCHER)),
                (3, text("RegisterStatusNotifierItem")),
                (6, text(WATCHER)),
            ],
            &[text(&name)],
        )?;
        let mut revision = 1u32;
        loop {
            if state.transport.stopped.load(Ordering::Acquire) {
                return Ok(());
            }
            let message = match bus.pending_calls.pop_front() {
                Some(message) => Some(message),
                None => bus.buffered_message()?,
            };
            if let Some(message) = message {
                if message.reply_serial() == Some(registration) {
                    if message.kind != 2 {
                        return Ok(());
                    }
                    state.available.store(true, Ordering::Release);
                } else if message.kind == 1 {
                    let result = dispatch(
                        &message,
                        &pixmap,
                        state.visible.load(Ordering::Relaxed),
                        state.playing.load(Ordering::Relaxed),
                        revision,
                        on_cmd,
                    );
                    bus.reply(&message, result)?;
                } else if host_lost(&message) {
                    return Ok(());
                }
                continue;
            }
            match bus.poll(libc::POLLIN)? {
                Ready::Socket => bus.read_input()?,
                Ready::Wake => {
                    revision = revision.wrapping_add(1);
                    bus.send(
                        4,
                        &[
                            (1, Value::Path("/MenuBar".into())),
                            (2, text(MENU)),
                            (3, text("LayoutUpdated")),
                        ],
                        &[Value::U32(revision), Value::I32(0)],
                    )?;
                }
            }
        }
    }

    fn host_lost(message: &Message) -> bool {
        if message.kind != 4 { return false; }
        match (message.text(2), message.text(3), message.body.as_slice()) {
            (Some("org.freedesktop.DBus"), Some("NameOwnerChanged"),
             [Value::String(name), Value::String(old), Value::String(new)]) =>
                name == WATCHER && !old.is_empty() && old != new,
            (Some(WATCHER), Some("StatusNotifierHostUnregistered"), _) => true,
            (Some(PROPS), Some("PropertiesChanged"), [Value::String(name), Value::Array(_, props), ..])
                if name == WATCHER => props.iter().any(|entry| matches!(entry, Value::Struct(pair)
                    if matches!(pair.as_slice(), [Value::String(key), Value::Variant(value)]
                        if key == "IsStatusNotifierHostRegistered" && **value == Value::Bool(false)))),
            _ => false,
        }
    }

    fn argb(rgba: &[u8]) -> Vec<Value> {
        rgba.chunks_exact(4)
            .flat_map(|pixel| [pixel[3], pixel[0], pixel[1], pixel[2]])
            .map(Value::Byte)
            .collect()
    }

    fn pixmap() -> io::Result<Value> {
        let image = image::load_from_memory(include_bytes!("../assets/flyplayer_icon_64.png"))
            .map_err(io::Error::other)?
            .into_rgba8();
        Ok(Value::Array(
            "(iiay)".into(),
            vec![Value::Struct(vec![
                Value::I32(image.width() as i32),
                Value::I32(image.height() as i32),
                Value::Array("y".into(), argb(image.as_raw())),
            ])],
        ))
    }

    fn item_properties(id: i32, visible: bool, playing: bool, names: &[Value]) -> Value {
        let mut props = if id == 0 {
            vec![("children-display", text("submenu"))]
        } else {
            let label = match id {
                1 => {
                    if visible {
                        "Hide"
                    } else {
                        "Show"
                    }
                }
                2 => {
                    if playing {
                        "Pause"
                    } else {
                        "Play"
                    }
                }
                3 => "Next",
                _ => "Quit",
            };
            vec![
                ("label", text(label)),
                ("enabled", Value::Bool(true)),
                ("visible", Value::Bool(true)),
            ]
        };
        if !names.is_empty() {
            props.retain(|(name, _)| names.contains(&text(name)));
        }
        dictionary(props)
    }

    fn layout(id: i32, depth: i32, names: &[Value], visible: bool, playing: bool) -> Value {
        let children = if id == 0 && depth != 0 {
            (1..=4)
                .map(|child| Value::Variant(Box::new(layout(child, 0, names, visible, playing))))
                .collect()
        } else {
            Vec::new()
        };
        Value::Struct(vec![
            Value::I32(id),
            item_properties(id, visible, playing, names),
            Value::Array("v".into(), children),
        ])
    }

    fn event(id: i32, name: &str, on_cmd: &Callback) -> bool {
        let command = match id {
            1 => TrayCommand::ToggleShowHide,
            2 => TrayCommand::PlayPause,
            3 => TrayCommand::Next,
            4 => TrayCommand::Quit,
            _ => return false,
        };
        if name == "clicked" {
            on_cmd(command);
        }
        true
    }

    fn dispatch(
        call: &Message,
        pixmap: &Value,
        visible: bool,
        playing: bool,
        revision: u32,
        on_cmd: &Callback,
    ) -> Result<Vec<Value>, (&'static str, &'static str)> {
        let path = call.text(1).unwrap_or("");
        let interface = call.text(2).unwrap_or("");
        let member = call.text(3).unwrap_or("");
        if !matches!(path, "/StatusNotifierItem" | "/MenuBar") {
            return Err(("UnknownObject", "Unknown tray object"));
        }
        if interface == PROPS {
            let expected = if path == "/MenuBar" { MENU } else { SNI };
            let properties = match call.body.first() {
                Some(Value::String(name)) if name == expected => {
                    if path == "/MenuBar" {
                        vec![
                            ("Version", Value::U32(3)),
                            ("TextDirection", text("ltr")),
                            ("Status", text("normal")),
                            ("IconThemePath", Value::Array("s".into(), vec![])),
                        ]
                    } else {
                        vec![
                            ("Category", text("ApplicationStatus")),
                            ("Id", text("flyplayer")),
                            ("Title", text("FlyPlayer")),
                            ("Status", text("Active")),
                            ("ItemIsMenu", Value::Bool(false)),
                            ("IconName", text("flyplayer")),
                            ("IconPixmap", pixmap.clone()),
                            ("Menu", Value::Path("/MenuBar".into())),
                        ]
                    }
                }
                _ => return Err(("UnknownInterface", "Unknown tray interface")),
            };
            return match (member, call.body.as_slice()) {
                ("GetAll", [_]) => Ok(vec![dictionary(properties)]),
                ("Get", [_, Value::String(name)]) => properties
                    .into_iter()
                    .find(|(key, _)| key == name)
                    .map(|(_, value)| vec![Value::Variant(Box::new(value))])
                    .ok_or(("UnknownProperty", "Unknown tray property")),
                _ => Err(("InvalidArgs", "Invalid property arguments")),
            };
        }
        if path == "/StatusNotifierItem" && interface == SNI {
            return match (member, call.body.as_slice()) {
                ("Activate", [Value::I32(_), Value::I32(_)]) => {
                    on_cmd(TrayCommand::ToggleShowHide);
                    Ok(vec![])
                }
                ("SecondaryActivate", [Value::I32(_), Value::I32(_)]) => {
                    on_cmd(TrayCommand::PlayPause);
                    Ok(vec![])
                }
                _ => Err(("UnknownMethod", "Unknown tray method")),
            };
        }
        if path == "/MenuBar" && interface == MENU {
            return match (member, call.body.as_slice()) {
                (
                    "GetLayout",
                    [Value::I32(id), Value::I32(depth), Value::Array(signature, names)],
                ) if (0..=4).contains(id) && signature == "s" => Ok(vec![
                    Value::U32(revision),
                    layout(*id, *depth, names, visible, playing),
                ]),
                (
                    "GetGroupProperties",
                    [Value::Array(ids_sig, ids), Value::Array(names_sig, names)],
                ) if ids_sig == "i" && names_sig == "s" => {
                    let ids = if ids.is_empty() {
                        (0..=4).map(Value::I32).collect()
                    } else {
                        ids.clone()
                    };
                    Ok(vec![Value::Array(
                        "(ia{sv})".into(),
                        ids.iter()
                            .filter_map(|id| match id {
                                Value::I32(id) if (0..=4).contains(id) => {
                                    Some(Value::Struct(vec![
                                        Value::I32(*id),
                                        item_properties(*id, visible, playing, names),
                                    ]))
                                }
                                _ => None,
                            })
                            .collect(),
                    )])
                }
                (
                    "GetProperty", [Value::I32(id), Value::String(name)],
                ) if (0..=4).contains(id) => {
                    let Value::Array(_, props) = item_properties(*id, visible, playing, &[text(name)]) else { unreachable!() };
                    match props.into_iter().next() {
                        Some(Value::Struct(mut pair)) => Ok(vec![pair.remove(1)]),
                        _ => Err(("UnknownProperty", "Unknown menu property")),
                    }
                }
                ("EventGroup", [Value::Array(sig, events)]) if sig == "(isvu)" => {
                    let mut errors = Vec::new();
                    for entry in events {
                        if let Value::Struct(fields) = entry {
                            if let [Value::I32(id), Value::String(name), Value::Variant(_), Value::U32(_)] = fields.as_slice() {
                                if !event(*id, name, on_cmd) { errors.push(Value::I32(*id)); }
                            }
                        }
                    }
                    Ok(vec![Value::Array("i".into(), errors)])
                }
                ("AboutToShowGroup", [Value::Array(sig, ids)]) if sig == "i" => {
                    let errors = ids.iter().filter(|id| !matches!(id, Value::I32(0..=4))).cloned().collect();
                    Ok(vec![Value::Array("i".into(), vec![]), Value::Array("i".into(), errors)])
                }
                (
                    "Event",
                    [Value::I32(id), Value::String(name), Value::Variant(_), Value::U32(_)],
                ) => {
                    if event(*id, name, on_cmd) {
                        Ok(vec![])
                    } else {
                        Err(("InvalidArgs", "Unknown menu item"))
                    }
                }
                ("AboutToShow", [Value::I32(id)]) if (0..=4).contains(id) => {
                    Ok(vec![Value::Bool(false)])
                }
                _ => Err(("UnknownMethod", "Unknown menu method")),
            };
        }
        Err(("UnknownInterface", "Unknown tray interface"))
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::mpris::imp::{decode_message, encode_message};
        use std::sync::Mutex;

        fn call(path: &str, interface: &str, member: &str, body: &[Value]) -> Message {
            decode_message(
                &encode_message(
                    1,
                    0,
                    1,
                    &[
                        (1, Value::Path(path.into())),
                        (2, text(interface)),
                        (3, text(member)),
                    ],
                    body,
                )
                .unwrap(),
            )
            .unwrap()
        }

        fn read_message(server: &mut UnixStream) -> Message {
            use std::io::Read;
            let mut bytes = vec![0; 16];
            server.read_exact(&mut bytes).unwrap();
            let length = crate::mpris::imp::frame_length(&bytes).unwrap().unwrap();
            bytes.resize(length, 0);
            server.read_exact(&mut bytes[16..]).unwrap();
            decode_message(&bytes).unwrap()
        }

        fn reply(server: &mut UnixStream, request: &Message, body: &[Value]) {
            use std::io::Write;
            server
                .write_all(
                    &encode_message(2, 0, 100, &[(5, Value::U32(request.serial))], body).unwrap(),
                )
                .unwrap();
        }

        fn mock_worker() -> (Worker, UnixStream) {
            mock_worker_with_callback(Box::new(|_| {}))
        }

        fn mock_worker_with_callback(callback: Callback) -> (Worker, UnixStream) {
            use std::io::{Read, Write};
            let (client, mut server) = UnixStream::pair().unwrap();
            server
                .set_read_timeout(Some(std::time::Duration::from_secs(3)))
                .unwrap();
            let worker = Worker::spawn(callback, move || Ok(client)).unwrap();
            let mut line = Vec::new();
            while !line.ends_with(b"\r\n") {
                let mut byte = [0];
                server.read_exact(&mut byte).unwrap();
                line.push(byte[0]);
            }
            assert!(line.starts_with(b"\0AUTH EXTERNAL "));
            server
                .write_all(b"OK 0123456789abcdef0123456789abcdef\r\n")
                .unwrap();
            let mut begin = [0; 7];
            server.read_exact(&mut begin).unwrap();
            assert_eq!(&begin, b"BEGIN\r\n");
            let hello = read_message(&mut server);
            assert_eq!(hello.text(3), Some("Hello"));
            reply(&mut server, &hello, &[text(":1.42")]);
            (worker, server)
        }

        #[test]
        fn unavailable_watcher_closes_bus_without_registering() {
            use std::io::Read;
            let (mut worker, mut server) = mock_worker();
            let owner = read_message(&mut server);
            assert_eq!(owner.text(3), Some("NameHasOwner"));
            reply(&mut server, &owner, &[Value::Bool(false)]);
            assert_eq!(server.read(&mut [0]).unwrap(), 0);
            worker.shutdown();
            assert!(!worker.available());
            assert!(worker.thread.is_none());
        }

        #[test]
        fn watcher_without_host_closes_bus_without_registering() {
            use std::io::Read;
            let (mut worker, mut server) = mock_worker();
            let owner = read_message(&mut server);
            reply(&mut server, &owner, &[Value::Bool(true)]);
            for _ in 0..2 {
                let subscription = read_message(&mut server);
                assert_eq!(subscription.text(3), Some("AddMatch"));
                reply(&mut server, &subscription, &[]);
            }
            let host = read_message(&mut server);
            assert_eq!(host.text(3), Some("Get"));
            reply(
                &mut server,
                &host,
                &[Value::Variant(Box::new(Value::Bool(false)))],
            );
            assert_eq!(server.read(&mut [0]).unwrap(), 0);
            worker.shutdown();
            assert!(!worker.available());
        }

        #[test]
        fn registration_serves_reentrant_calls_and_shutdown_wakes_poll() {
            use std::io::Write;
            let (mut worker, mut server) = mock_worker();
            let owner = read_message(&mut server);
            reply(&mut server, &owner, &[Value::Bool(true)]);
            for _ in 0..2 {
                let subscription = read_message(&mut server);
                assert_eq!(subscription.text(3), Some("AddMatch"));
                reply(&mut server, &subscription, &[]);
            }
            let host = read_message(&mut server);
            reply(
                &mut server,
                &host,
                &[Value::Variant(Box::new(Value::Bool(true)))],
            );
            let name = read_message(&mut server);
            assert_eq!(name.text(3), Some("RequestName"));
            assert_eq!(
                name.body[0],
                text(&format!(
                    "org.kde.StatusNotifierItem-{}-1",
                    std::process::id()
                ))
            );
            reply(&mut server, &name, &[Value::U32(1)]);
            let register = read_message(&mut server);
            assert_eq!(register.text(3), Some("RegisterStatusNotifierItem"));
            assert!(!worker.available());
            let property_call = encode_message(
                1,
                0,
                200,
                &[
                    (1, Value::Path("/StatusNotifierItem".into())),
                    (2, text(PROPS)),
                    (3, text("GetAll")),
                ],
                &[text(SNI)],
            )
            .unwrap();
            server.write_all(&property_call).unwrap();
            let properties = read_message(&mut server);
            assert_eq!(properties.kind, 2);
            assert_eq!(properties.reply_serial(), Some(200));
            reply(&mut server, &register, &[]);
            server.write_all(&property_call).unwrap();
            read_message(&mut server);
            assert!(worker.available());
            worker.update(false, true);
            let changed = read_message(&mut server);
            assert_eq!(changed.text(3), Some("LayoutUpdated"));
            worker.shutdown();
            assert!(!worker.available());
        }

        #[test]
        fn watcher_disappearance_notifies_ui_and_worker_finishes() {
            use std::io::Write;
            use std::sync::mpsc;
            let (send, receive) = mpsc::channel();
            let (mut worker, mut server) = mock_worker_with_callback(Box::new(move |command| {
                send.send(command).unwrap();
            }));
            let owner = read_message(&mut server);
            reply(&mut server, &owner, &[Value::Bool(true)]);
            for _ in 0..2 {
                let subscription = read_message(&mut server);
                assert_eq!(subscription.text(3), Some("AddMatch"));
                reply(&mut server, &subscription, &[]);
            }
            let host = read_message(&mut server);
            reply(
                &mut server,
                &host,
                &[Value::Variant(Box::new(Value::Bool(true)))],
            );
            let name = read_message(&mut server);
            reply(&mut server, &name, &[Value::U32(1)]);
            let registration = read_message(&mut server);
            reply(&mut server, &registration, &[]);
            server
                .write_all(
                    &encode_message(
                        4,
                        0,
                        201,
                        &[
                            (1, Value::Path("/org/freedesktop/DBus".into())),
                            (2, text("org.freedesktop.DBus")),
                            (3, text("NameOwnerChanged")),
                        ],
                        &[text(WATCHER), text(":1.50"), text("")],
                    )
                    .unwrap(),
                )
                .unwrap();
            assert_eq!(
                receive
                    .recv_timeout(std::time::Duration::from_secs(3))
                    .unwrap(),
                TrayCommand::HostLost
            );
            worker.thread.take().unwrap().join().unwrap();
            assert!(!worker.available());
            assert!(worker.finished());
            worker.shutdown();
        }

        #[test]
        fn host_replacement_and_last_host_loss() {
            let signal = |interface, member, body: &[Value]| {
                let mut msg = call("/StatusNotifierWatcher", interface, member, body);
                msg.kind = 4;
                host_lost(&msg)
            };
            assert!(signal("org.freedesktop.DBus", "NameOwnerChanged", &[text(WATCHER), text(":1.4"), text(":1.5")]));
            assert!(signal(WATCHER, "StatusNotifierHostUnregistered", &[]));
            for present in [true, false] {
                assert_eq!(signal(PROPS, "PropertiesChanged", &[text(WATCHER),
                    dictionary(vec![("IsStatusNotifierHostRegistered", Value::Bool(present))]),
                    Value::Array("s".into(), vec![])]), !present);
            }
        }

        #[test]
        fn grouped_menu_calls_deliver_clicks_and_report_invalid_ids() {
            let (tx, rx) = std::sync::mpsc::channel();
            let cb: Callback = Box::new(move |cmd| tx.send(cmd).unwrap());
            let run = |method, args: &[Value]| dispatch(&call("/MenuBar", MENU, method, args), &pixmap().unwrap(), true, false, 1, &cb).unwrap();
            let invalid = Value::Array("i".into(), vec![Value::I32(99)]);
            let events = [2, 99].map(|id| Value::Struct(vec![Value::I32(id), text("clicked"), Value::Variant(Box::new(Value::I32(0))), Value::U32(0)]));
            assert_eq!(run("EventGroup", &[Value::Array("(isvu)".into(), events.to_vec())]), vec![invalid.clone()]);
            assert_eq!(rx.try_recv().unwrap(), TrayCommand::PlayPause);
            assert_eq!(run("AboutToShowGroup", std::slice::from_ref(&invalid))[1], invalid);
            assert_eq!(run("GetProperty", &[Value::I32(2), text("label")]), vec![Value::Variant(Box::new(text("Play")))]);
        }

        #[test]
        fn menu_groups_properties_and_noop_events() {
            let callback: Callback = Box::new(|_| panic!("unexpected activation"));
            let pixmap = pixmap().unwrap();
            let request = call(
                "/MenuBar",
                MENU,
                "GetGroupProperties",
                &[
                    Value::Array("i".into(), vec![Value::I32(1), Value::I32(2)]),
                    Value::Array("s".into(), vec![text("label")]),
                ],
            );
            let result = dispatch(&request, &pixmap, false, true, 1, &callback).unwrap();
            let Value::Array(_, items) = &result[0] else {
                panic!()
            };
            assert_eq!(items.len(), 2);
            assert_eq!(
                items[0],
                Value::Struct(vec![
                    Value::I32(1),
                    dictionary(vec![("label", text("Show"))])
                ])
            );
            assert_eq!(
                items[1],
                Value::Struct(vec![
                    Value::I32(2),
                    dictionary(vec![("label", text("Pause"))])
                ])
            );
            for member in ["Get", "GetAll"] {
                let mut args = vec![text(MENU)];
                if member == "Get" {
                    args.push(text("Version"));
                }
                let request = call("/MenuBar", PROPS, member, &args);
                let result = dispatch(&request, &pixmap, false, true, 1, &callback).unwrap();
                assert_eq!(
                    decode_message(&encode_message(2, 0, 2, &[], &result).unwrap())
                        .unwrap()
                        .body,
                    result
                );
            }
            let request = call("/MenuBar", MENU, "AboutToShow", &[Value::I32(0)]);
            assert_eq!(
                dispatch(&request, &pixmap, false, true, 1, &callback).unwrap(),
                vec![Value::Bool(false)]
            );
            assert!(event(1, "hovered", &callback));
            assert!(!event(5, "clicked", &callback));
            assert!(dispatch(
                &call("/missing", MENU, "GetAll", &[]),
                &pixmap,
                false,
                true,
                1,
                &callback
            )
            .is_err());
        }

        #[test]
        fn menu_layout_and_events_round_trip() {
            let commands = Arc::new(Mutex::new(Vec::new()));
            let sink = commands.clone();
            let callback: Callback = Box::new(move |cmd| sink.lock().unwrap().push(cmd));
            let pixmap = pixmap().unwrap();
            let request = call(
                "/MenuBar",
                MENU,
                "GetLayout",
                &[
                    Value::I32(0),
                    Value::I32(-1),
                    Value::Array("s".into(), vec![]),
                ],
            );
            let result = dispatch(&request, &pixmap, true, false, 1, &callback).unwrap();
            let reply =
                decode_message(&encode_message(2, 0, 2, &[(5, Value::U32(1))], &result).unwrap())
                    .unwrap();
            assert_eq!(reply.body, result);
            let Value::Struct(root) = &result[1] else {
                panic!()
            };
            let Value::Array(_, children) = &root[2] else {
                panic!()
            };
            assert_eq!(children.len(), 4);
            for id in 1..=4 {
                let request = call(
                    "/MenuBar",
                    MENU,
                    "Event",
                    &[
                        Value::I32(id),
                        text("clicked"),
                        Value::Variant(Box::new(Value::I32(0))),
                        Value::U32(0),
                    ],
                );
                assert!(dispatch(&request, &pixmap, true, false, 1, &callback).is_ok());
            }
            assert_eq!(
                *commands.lock().unwrap(),
                vec![
                    TrayCommand::ToggleShowHide,
                    TrayCommand::PlayPause,
                    TrayCommand::Next,
                    TrayCommand::Quit
                ]
            );
        }

        #[test]
        fn sni_properties_and_activation_round_trip() {
            let callback: Callback = Box::new(|cmd| assert_eq!(cmd, TrayCommand::ToggleShowHide));
            let pixmap = pixmap().unwrap();
            let request = call("/StatusNotifierItem", PROPS, "GetAll", &[text(SNI)]);
            let result = dispatch(&request, &pixmap, false, false, 1, &callback).unwrap();
            assert_eq!(
                decode_message(&encode_message(2, 0, 2, &[], &result).unwrap())
                    .unwrap()
                    .body,
                result
            );
            let request = call(
                "/StatusNotifierItem",
                SNI,
                "Activate",
                &[Value::I32(0), Value::I32(0)],
            );
            assert!(dispatch(&request, &pixmap, false, false, 1, &callback).is_ok());
        }

        #[test]
        fn pixels_are_big_endian_argb() {
            assert_eq!(
                argb(&[1, 2, 3, 4, 255, 128, 0, 9]),
                vec![
                    Value::Byte(4),
                    Value::Byte(1),
                    Value::Byte(2),
                    Value::Byte(3),
                    Value::Byte(9),
                    Value::Byte(255),
                    Value::Byte(128),
                    Value::Byte(0)
                ]
            );
        }

        #[test]
        fn missing_watcher_is_unavailable() {
            let reply =
                decode_message(&encode_message(2, 0, 2, &[], &[Value::Bool(false)]).unwrap())
                    .unwrap();
            assert!(!watcher_present(&reply));
            let mut handle = super::super::TrayHandle::new_disabled();
            handle.set_enabled(false, |_| panic!("disabled tray command"));
            assert!(!handle.is_available());
            assert!(handle.worker.is_none());
            handle.shutdown();
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn hide_requires_opt_in_and_available_host() {
        assert!(!super::should_hide(false, false));
        assert!(!super::should_hide(false, true));
        assert!(super::should_hide(true, true));
        assert!(!super::should_hide(true, false));
    }
}

#[cfg(windows)]
mod imp {
    use super::{Callback, TrayCommand};
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{mpsc, Arc};
    use std::thread::{self, JoinHandle};

    type Hwnd = *mut c_void;
    const WM_CLOSE: u32 = 0x10;
    const WM_TRAY: u32 = 0x8001;

    #[repr(C)]
    struct Point {
        x: i32,
        y: i32,
    }
    #[repr(C)]
    struct Message {
        hwnd: Hwnd,
        message: u32,
        wparam: usize,
        lparam: isize,
        time: u32,
        point: Point,
    }
    #[repr(C)]
    struct WindowClass {
        style: u32,
        procedure: unsafe extern "system" fn(Hwnd, u32, usize, isize) -> isize,
        class_extra: i32,
        window_extra: i32,
        instance: Hwnd,
        icon: Hwnd,
        cursor: Hwnd,
        background: Hwnd,
        menu: *const u16,
        name: *const u16,
    }
    #[repr(C)]
    struct NotifyIcon {
        size: u32,
        hwnd: Hwnd,
        id: u32,
        flags: u32,
        callback: u32,
        icon: Hwnd,
        tip: [u16; 128],
        state: u32,
        state_mask: u32,
        info: [u16; 256],
        version: u32,
        info_title: [u16; 64],
        info_flags: u32,
        guid: [u8; 16],
        balloon_icon: Hwnd,
    }

    #[link(name = "shell32")]
    extern "system" {
        fn Shell_NotifyIconW(action: u32, data: *const NotifyIcon) -> i32;
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GetModuleHandleW(name: *const u16) -> Hwnd;
    }
    #[link(name = "user32")]
    extern "system" {
        fn RegisterClassW(class: *const WindowClass) -> u16;
        fn UnregisterClassW(name: *const u16, instance: Hwnd) -> i32;
        fn CreateWindowExW(
            ex: u32,
            class: *const u16,
            title: *const u16,
            style: u32,
            x: i32,
            y: i32,
            width: i32,
            height: i32,
            parent: Hwnd,
            menu: Hwnd,
            instance: Hwnd,
            param: *mut c_void,
        ) -> Hwnd;
        fn DefWindowProcW(hwnd: Hwnd, message: u32, wparam: usize, lparam: isize) -> isize;
        #[cfg_attr(target_pointer_width = "32", link_name = "SetWindowLongW")]
        fn SetWindowLongPtrW(hwnd: Hwnd, index: i32, value: isize) -> isize;
        #[cfg_attr(target_pointer_width = "32", link_name = "GetWindowLongW")]
        fn GetWindowLongPtrW(hwnd: Hwnd, index: i32) -> isize;
        fn GetMessageW(message: *mut Message, hwnd: Hwnd, min: u32, max: u32) -> i32;
        fn TranslateMessage(message: *const Message) -> i32;
        fn DispatchMessageW(message: *const Message) -> isize;
        fn PostMessageW(hwnd: Hwnd, message: u32, wparam: usize, lparam: isize) -> i32;
        fn PostQuitMessage(code: i32);
        fn DestroyWindow(hwnd: Hwnd) -> i32;
        fn DestroyIcon(icon: Hwnd) -> i32;
        fn LoadImageW(
            instance: Hwnd,
            name: *const u16,
            kind: u32,
            width: i32,
            height: i32,
            flags: u32,
        ) -> Hwnd;
        fn RegisterWindowMessageW(name: *const u16) -> u32;
        fn CreatePopupMenu() -> Hwnd;
        fn AppendMenuW(menu: Hwnd, flags: u32, id: usize, text: *const u16) -> i32;
        fn TrackPopupMenuEx(
            menu: Hwnd,
            flags: u32,
            x: i32,
            y: i32,
            hwnd: Hwnd,
            params: *const c_void,
        ) -> u32;
        fn DestroyMenu(menu: Hwnd) -> i32;
        fn SetForegroundWindow(hwnd: Hwnd) -> i32;
        fn GetCursorPos(point: *mut Point) -> i32;
    }

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(Some(0)).collect()
    }

    struct State {
        available: AtomicBool,
        visible: AtomicBool,
        playing: AtomicBool,
    }
    struct Context {
        state: Arc<State>,
        on_cmd: Callback,
        icon: NotifyIcon,
        taskbar_created: u32,
        menu_owner: Hwnd,
    }

    pub(super) struct Worker {
        state: Arc<State>,
        hwnd: isize,
        thread: Option<JoinHandle<()>>,
    }

    impl Worker {
        pub(super) fn start(on_cmd: Callback) -> Option<Self> {
            let state = Arc::new(State {
                available: AtomicBool::new(false),
                visible: AtomicBool::new(true),
                playing: AtomicBool::new(false),
            });
            let worker_state = state.clone();
            let (send, receive) = mpsc::sync_channel(1);
            let thread = thread::Builder::new()
                .name("tray".into())
                .stack_size(128 * 1024)
                .spawn(move || unsafe {
                    let instance = GetModuleHandleW(std::ptr::null());
                    let class_name = wide("FlyPlayerTray");
                    let class = WindowClass {
                        style: 8,
                        procedure: window_proc,
                        class_extra: 0,
                        window_extra: 0,
                        instance,
                        icon: std::ptr::null_mut(),
                        cursor: std::ptr::null_mut(),
                        background: std::ptr::null_mut(),
                        menu: std::ptr::null(),
                        name: class_name.as_ptr(),
                    };
                    if RegisterClassW(&class) == 0 {
                        return;
                    }
                    let hwnd = CreateWindowExW(
                        0,
                        class_name.as_ptr(),
                        class_name.as_ptr(),
                        0,
                        0,
                        0,
                        0,
                        0,
                        -3isize as Hwnd,
                        std::ptr::null_mut(),
                        instance,
                        std::ptr::null_mut(),
                    );
                    if hwnd.is_null() {
                        UnregisterClassW(class_name.as_ptr(), instance);
                        return;
                    }
                    let broadcast = CreateWindowExW(
                        0,
                        class_name.as_ptr(),
                        class_name.as_ptr(),
                        0,
                        0,
                        0,
                        0,
                        0,
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        instance,
                        std::ptr::null_mut(),
                    );
                    if broadcast.is_null() {
                        DestroyWindow(hwnd);
                        UnregisterClassW(class_name.as_ptr(), instance);
                        return;
                    }
                    let mut icon = LoadImageW(instance, 1usize as *const u16, 1, 32, 32, 0);
                    if icon.is_null() {
                        icon = LoadImageW(
                            std::ptr::null_mut(),
                            32512usize as *const u16,
                            1,
                            32,
                            32,
                            0,
                        );
                    }
                    let mut notify: NotifyIcon = std::mem::zeroed();
                    notify.size = std::mem::size_of::<NotifyIcon>() as u32;
                    notify.hwnd = hwnd;
                    notify.id = 1;
                    notify.flags = 7;
                    notify.callback = WM_TRAY;
                    notify.icon = icon;
                    let tip = wide("FlyPlayer");
                    notify.tip[..tip.len()].copy_from_slice(&tip);
                    let mut context = Box::new(Context {
                        state: worker_state,
                        on_cmd,
                        icon: notify,
                        taskbar_created: RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()),
                        menu_owner: broadcast,
                    });
                    let pointer = (&mut *context) as *mut Context as isize;
                    SetWindowLongPtrW(hwnd, -21, pointer);
                    if !broadcast.is_null() {
                        SetWindowLongPtrW(broadcast, -21, pointer);
                    }
                    context.state.available.store(
                        !icon.is_null() && Shell_NotifyIconW(0, &context.icon) != 0,
                        Ordering::Release,
                    );
                    if send.send(hwnd as isize).is_ok() {
                        let mut message: Message = std::mem::zeroed();
                        while GetMessageW(&mut message, std::ptr::null_mut(), 0, 0) > 0 {
                            TranslateMessage(&message);
                            DispatchMessageW(&message);
                        }
                    }
                    context.state.available.store(false, Ordering::Release);
                    Shell_NotifyIconW(2, &context.icon);
                    SetWindowLongPtrW(hwnd, -21, 0);
                    if !broadcast.is_null() {
                        SetWindowLongPtrW(broadcast, -21, 0);
                        DestroyWindow(broadcast);
                    }
                    DestroyWindow(hwnd);
                    if !icon.is_null() {
                        DestroyIcon(icon);
                    }
                    UnregisterClassW(class_name.as_ptr(), instance);
                })
                .ok()?;
            match receive.recv() {
                Ok(hwnd) => Some(Self {
                    state,
                    hwnd,
                    thread: Some(thread),
                }),
                Err(_) => {
                    let _ = thread.join();
                    None
                }
            }
        }
        pub(super) fn available(&self) -> bool {
            self.state.available.load(Ordering::Acquire)
        }
        pub(super) fn update(&self, visible: bool, playing: bool) {
            self.state.visible.store(visible, Ordering::Relaxed);
            self.state.playing.store(playing, Ordering::Relaxed);
        }
        pub(super) fn shutdown(&mut self) {
            unsafe {
                PostMessageW(self.hwnd as Hwnd, WM_CLOSE, 0, 0);
            }
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    unsafe extern "system" fn window_proc(
        hwnd: Hwnd,
        message: u32,
        wparam: usize,
        lparam: isize,
    ) -> isize {
        let pointer = GetWindowLongPtrW(hwnd, -21) as *mut Context;
        if pointer.is_null() {
            return DefWindowProcW(hwnd, message, wparam, lparam);
        }
        let context = &*pointer;
        if message == context.taskbar_created && message != 0 {
            let added = Shell_NotifyIconW(0, &context.icon) != 0;
            if context.state.available.swap(added, Ordering::AcqRel) && !added {
                (context.on_cmd)(TrayCommand::HostLost);
            }
            return 0;
        }
        match message {
            WM_CLOSE => {
                PostQuitMessage(0);
                0
            }
            WM_TRAY => {
                match lparam as u32 {
                    0x202 | 0x203 => (context.on_cmd)(TrayCommand::ToggleShowHide),
                    0x205 | 0x7b => popup(context),
                    _ => {}
                }
                0
            }
            0x7b => {
                popup(context);
                0
            }
            _ => DefWindowProcW(hwnd, message, wparam, lparam),
        }
    }

    unsafe fn popup(context: &Context) {
        let menu = CreatePopupMenu();
        if menu.is_null() {
            return;
        }
        for (id, label) in [
            if context.state.visible.load(Ordering::Relaxed) {
                "Hide"
            } else {
                "Show"
            },
            if context.state.playing.load(Ordering::Relaxed) {
                "Pause"
            } else {
                "Play"
            },
            "Next",
            "Quit",
        ]
        .iter()
        .enumerate()
        {
            AppendMenuW(menu, 0, id + 1, wide(label).as_ptr());
        }
        let mut point = Point { x: 0, y: 0 };
        GetCursorPos(&mut point);
        SetForegroundWindow(context.menu_owner);
        let selected = TrackPopupMenuEx(
            menu,
            0x100 | 2,
            point.x,
            point.y,
            context.menu_owner,
            std::ptr::null(),
        );
        PostMessageW(context.menu_owner, 0, 0, 0);
        DestroyMenu(menu);
        if let Some(command) = match selected {
            1 => Some(TrayCommand::ToggleShowHide),
            2 => Some(TrayCommand::PlayPause),
            3 => Some(TrayCommand::Next),
            4 => Some(TrayCommand::Quit),
            _ => None,
        } {
            (context.on_cmd)(command);
        }
    }
}
