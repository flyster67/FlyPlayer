//! Dependency-free Windows System Media Transport Controls.
//!
//! Call `start` on the UI thread after showing the window, and keep the handle
//! on that thread. Commands can arrive on a Windows thread; the callback should
//! queue them onto the application's event loop. Unsupported/headless systems
//! silently get an inactive handle. No worker or polling is needed.

#[derive(Clone, Debug)]
pub struct SmtcSnapshot {
    pub status: &'static str,
    pub title: String,
    pub artist: String,
}

// Shared with Linux tests, without unused helpers in non-Windows release builds.
#[cfg(any(windows, test))]
mod helpers {
    use super::SmtcSnapshot;
    use crate::remote::MediaCommand;

    pub(super) const MAX_METADATA_UNITS: usize = 1024;

    pub(super) fn playback_status(status: &str) -> i32 {
        let status = status.trim();
        if status.eq_ignore_ascii_case("Playing") {
            3
        } else if status.eq_ignore_ascii_case("Paused") {
            4
        } else {
            // Windows.Media.MediaPlaybackStatus.Stopped is 2, not 5.
            2
        }
    }

    pub(super) fn button_command(button: i32) -> Option<MediaCommand> {
        match button {
            0 => Some(MediaCommand::Play),
            1 => Some(MediaCommand::Pause),
            2 => Some(MediaCommand::Stop),
            6 => Some(MediaCommand::Next),
            7 => Some(MediaCommand::Previous),
            _ => None,
        }
    }

    /// Length-delimited HSTRING data: no terminator or split surrogate pairs.
    pub(super) fn utf16_truncated(text: &str, max_units: usize) -> Vec<u16> {
        let mut result = Vec::with_capacity(text.len().min(max_units));
        for ch in text.chars() {
            // Embedded NULs are unsuitable for system UI text.
            let ch = if ch == '\0' { ' ' } else { ch };
            if ch.len_utf16() > max_units - result.len() {
                break;
            }
            result.extend_from_slice(ch.encode_utf16(&mut [0; 2]));
        }
        result
    }

    #[derive(Debug, PartialEq, Eq)]
    pub(super) struct Metadata {
        pub title: Vec<u16>,
        pub artist: Vec<u16>,
    }

    /// Compare the displayed text, independently of playback status. Callers
    /// retain this value only after DisplayUpdater.Update succeeds.
    pub(super) fn changed_metadata(
        previous: Option<&Metadata>,
        snapshot: &SmtcSnapshot,
    ) -> Option<Metadata> {
        let next = Metadata {
            title: utf16_truncated(&snapshot.title, MAX_METADATA_UNITS),
            artist: utf16_truncated(&snapshot.artist, MAX_METADATA_UNITS),
        };
        (previous != Some(&next)).then_some(next)
    }
}

#[cfg(not(windows))]
mod imp {
    use super::SmtcSnapshot;

    pub struct SmtcHandle;

    impl SmtcHandle {
        pub fn start<F>(_on_command: F) -> Self
        where
            F: Fn(crate::remote::MediaCommand) + Send + Sync + 'static,
        {
            Self
        }

        pub fn update(&self, snapshot: SmtcSnapshot) {
            let _ = (snapshot.status, snapshot.title, snapshot.artist);
        }

        pub fn shutdown(&mut self) {}
    }
}

#[cfg(windows)]
mod imp {
    use super::helpers::{button_command, changed_metadata, playback_status, Metadata};
    use super::SmtcSnapshot;
    use crate::remote::MediaCommand;
    use std::cell::RefCell;
    use std::ffi::c_void;
    use std::panic::{catch_unwind, AssertUnwindSafe};
    use std::ptr::{self, NonNull};
    use std::rc::Rc;
    use std::sync::atomic::{fence, AtomicBool, AtomicU32, Ordering};

    type Object = *mut c_void;
    type HResult = i32;
    type QueryInterface = unsafe extern "system" fn(Object, *const Guid, *mut Object) -> HResult;
    type RefCount = unsafe extern "system" fn(Object) -> u32;
    type GetObject = unsafe extern "system" fn(Object, *mut Object) -> HResult;
    type SetObject = unsafe extern "system" fn(Object, Object) -> HResult;
    type SetInt = unsafe extern "system" fn(Object, i32) -> HResult;
    type SetBool = unsafe extern "system" fn(Object, u8) -> HResult;
    type Action = unsafe extern "system" fn(Object) -> HResult;
    type CreateString = unsafe extern "system" fn(*const u16, u32, *mut Object) -> HResult;
    type DeleteString = unsafe extern "system" fn(Object) -> HResult;
    type ActivationFactory = unsafe extern "system" fn(Object, *const Guid, *mut Object) -> HResult;
    type RoInitialize = unsafe extern "system" fn(u32) -> HResult;
    type RoUninitialize = unsafe extern "system" fn();
    type EnumWindows = unsafe extern "system" fn(
        u32,
        unsafe extern "system" fn(Object, isize) -> i32,
        isize,
    ) -> i32;
    type IsWindowVisible = unsafe extern "system" fn(Object) -> i32;
    type ThreadId = unsafe extern "system" fn() -> u32;

    const E_POINTER: HResult = 0x8000_4003_u32 as i32;
    const E_NOINTERFACE: HResult = 0x8000_4002_u32 as i32;
    const E_FAIL: HResult = 0x8000_4005_u32 as i32;
    const RPC_E_CHANGED_MODE: HResult = 0x8001_0106_u32 as i32;

    #[repr(C)]
    #[derive(PartialEq, Eq)]
    struct Guid {
        data1: u32,
        data2: u16,
        data3: u16,
        data4: [u8; 8],
    }

    impl Guid {
        const fn new(value: u128) -> Self {
            Self {
                data1: (value >> 96) as u32,
                data2: (value >> 80) as u16,
                data3: (value >> 64) as u16,
                data4: (value as u64).to_be_bytes(),
            }
        }
    }

    const IID_UNKNOWN: Guid = Guid::new(0x00000000_0000_0000_c000_000000000046);
    const IID_AGILE: Guid = Guid::new(0x94ea2b94_e9cc_49e0_c0ff_ee64ca8f5b90);
    const IID_INTEROP: Guid = Guid::new(0xddb0472d_c911_4a1f_86d9_dc3d71a95f5a);
    const IID_CONTROLS: Guid = Guid::new(0x99fa3ff4_1742_42a6_902e_087d41f965ec);
    const IID_BUTTON_ARGS: Guid = Guid::new(0xb7f47116_a56f_4dc8_9e11_92031f4a87c2);
    // WinRT parameterized IID for TypedEventHandler<SMTC, ButtonPressedEventArgs>.
    const IID_HANDLER: Guid = Guid::new(0x0557e996_7b23_5bae_aa81_ea0d671143a4);

    fn check(hr: HResult) -> Option<()> {
        (hr >= 0).then_some(())
    }

    // Only kernel32 imports; all user32/combase entry points are resolved below.
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LoadLibraryA(name: *const u8) -> Object;
        fn GetProcAddress(module: Object, name: *const u8) -> Object;
        fn FreeLibrary(module: Object) -> i32;
    }

    struct Library(NonNull<c_void>);

    impl Library {
        unsafe fn load(name: &[u8]) -> Option<Self> {
            NonNull::new(unsafe { LoadLibraryA(name.as_ptr()) }).map(Self)
        }

        unsafe fn symbol(&self, name: &[u8]) -> Option<NonNull<c_void>> {
            NonNull::new(unsafe { GetProcAddress(self.0.as_ptr(), name.as_ptr()) })
        }
    }

    impl Drop for Library {
        fn drop(&mut self) {
            let _ = unsafe { FreeLibrary(self.0.as_ptr()) };
        }
    }

    struct Api {
        activation_factory: ActivationFactory,
        create_string: CreateString,
        delete_string: DeleteString,
        initialize: RoInitialize,
        uninitialize: RoUninitialize,
        enum_windows: EnumWindows,
        is_visible: IsWindowVisible,
        thread_id: ThreadId,
        _combase: Library,
        _user32: Library,
        _kernel32: Library,
    }

    impl Api {
        unsafe fn load() -> Option<Self> {
            // Each cast has a concrete function signature and a checked address.
            macro_rules! symbol {
                ($lib:ident, $name:literal, $ty:ty) => {
                    unsafe {
                        std::mem::transmute::<Object, $ty>(
                            $lib.symbol(concat!($name, "\0").as_bytes())?.as_ptr(),
                        )
                    }
                };
            }
            let combase = unsafe { Library::load(b"combase.dll\0") }?;
            let user32 = unsafe { Library::load(b"user32.dll\0") }?;
            let kernel32 = unsafe { Library::load(b"kernel32.dll\0") }?;
            Some(Self {
                activation_factory: symbol!(combase, "RoGetActivationFactory", ActivationFactory),
                create_string: symbol!(combase, "WindowsCreateString", CreateString),
                delete_string: symbol!(combase, "WindowsDeleteString", DeleteString),
                initialize: symbol!(combase, "RoInitialize", RoInitialize),
                uninitialize: symbol!(combase, "RoUninitialize", RoUninitialize),
                enum_windows: symbol!(user32, "EnumThreadWindows", EnumWindows),
                is_visible: symbol!(user32, "IsWindowVisible", IsWindowVisible),
                // GetCurrentThreadId is exported by kernel32, not user32.
                thread_id: symbol!(kernel32, "GetCurrentThreadId", ThreadId),
                _combase: combase,
                _user32: user32,
                _kernel32: kernel32,
            })
        }

        unsafe fn window(&self) -> Option<NonNull<c_void>> {
            struct Search {
                is_visible: IsWindowVisible,
                window: Object,
            }
            unsafe extern "system" fn visit(window: Object, data: isize) -> i32 {
                let Some(search) = (unsafe { (data as *mut Search).as_mut() }) else {
                    return 0;
                };
                if !window.is_null() && unsafe { (search.is_visible)(window) } != 0 {
                    search.window = window;
                    0
                } else {
                    1
                }
            }
            let thread_id = unsafe { (self.thread_id)() };
            if thread_id == 0 {
                return None;
            }
            let mut search = Search {
                is_visible: self.is_visible,
                window: ptr::null_mut(),
            };
            // EnumThreadWindows also returns zero when our callback finds a HWND.
            let _ =
                unsafe { (self.enum_windows)(thread_id, visit, &mut search as *mut _ as isize) };
            NonNull::new(search.window)
        }
    }

    struct Apartment {
        api: Rc<Api>,
        initialized: bool,
    }

    impl Apartment {
        unsafe fn initialize(api: Rc<Api>) -> Option<Self> {
            let hr = unsafe { (api.initialize)(0) }; // RO_INIT_SINGLETHREADED
            if hr != RPC_E_CHANGED_MODE {
                check(hr)?;
            }
            Some(Self {
                api,
                initialized: hr >= 0,
            })
        }
    }

    impl Drop for Apartment {
        fn drop(&mut self) {
            // Both S_OK and S_FALSE must be balanced, on the originating thread.
            if self.initialized {
                unsafe { (self.api.uninitialize)() };
            }
        }
    }

    struct HString<'a> {
        raw: Object,
        api: &'a Api,
    }

    impl<'a> HString<'a> {
        unsafe fn new(api: &'a Api, text: &[u16]) -> Option<Self> {
            let len = u32::try_from(text.len()).ok()?;
            let mut value = Self {
                raw: ptr::null_mut(),
                api,
            };
            check(unsafe { (api.create_string)(text.as_ptr(), len, &mut value.raw) })?;
            // A null HSTRING is the documented representation of the empty string.
            if !text.is_empty() && value.raw.is_null() {
                return None;
            }
            Some(value)
        }
    }

    impl Drop for HString<'_> {
        fn drop(&mut self) {
            if !self.raw.is_null() {
                let _ = check(unsafe { (self.api.delete_string)(self.raw) });
            }
        }
    }

    // Nullable function pointers also guard against incomplete COM vtables.
    #[repr(C)]
    struct UnknownVtable {
        query_interface: Option<QueryInterface>,
        add_ref: Option<RefCount>,
        release: Option<RefCount>,
    }

    #[repr(C)]
    struct InspectableVtable {
        _unknown: UnknownVtable,
        _inspectable: [usize; 3],
    }

    #[repr(C)]
    struct InteropVtable {
        // This interop interface inherits IInspectable, not just IUnknown.
        _base: InspectableVtable,
        get_for_window:
            Option<unsafe extern "system" fn(Object, Object, *const Guid, *mut Object) -> HResult>,
    }

    #[repr(C)]
    struct ControlsVtable {
        _base: InspectableVtable,
        _get_status: usize,
        set_status: Option<SetInt>,
        get_updater: Option<GetObject>,
        _get_sound_level: usize,
        _get_enabled: usize,
        set_enabled: Option<SetBool>,
        _get_play: usize,
        set_play: Option<SetBool>,
        _get_stop: usize,
        set_stop: Option<SetBool>,
        _get_pause: usize,
        set_pause: Option<SetBool>,
        _record_fast_forward_rewind: [usize; 6],
        _get_previous: usize,
        set_previous: Option<SetBool>,
        _get_next: usize,
        set_next: Option<SetBool>,
        _channel_up_down: [usize; 4],
        add_button: Option<unsafe extern "system" fn(Object, Object, *mut i64) -> HResult>,
        remove_button: Option<unsafe extern "system" fn(Object, i64) -> HResult>,
    }

    #[repr(C)]
    struct UpdaterVtable {
        _base: InspectableVtable,
        _get_type: usize,
        set_type: Option<SetInt>,
        _app_id_thumbnail: [usize; 4],
        get_music: Option<GetObject>,
        _video_image_copy: [usize; 3],
        clear: Option<Action>,
        update: Option<Action>,
    }

    #[repr(C)]
    struct MusicVtable {
        _base: InspectableVtable,
        _get_title: usize,
        set_title: Option<SetObject>,
        _album_artist: [usize; 2],
        _get_artist: usize,
        set_artist: Option<SetObject>,
    }

    #[repr(C)]
    struct ButtonArgsVtable {
        _base: InspectableVtable,
        get_button: Option<unsafe extern "system" fn(Object, *mut i32) -> HResult>,
    }

    #[repr(C)]
    struct HandlerVtable {
        _base: UnknownVtable,
        _invoke: unsafe extern "system" fn(Object, Object, Object) -> HResult,
    }

    /// Owns one COM reference. All interface/vtable pointers are checked on entry.
    struct ComPtr<V> {
        raw: NonNull<c_void>,
        vtable: NonNull<V>,
    }

    impl<V> ComPtr<V> {
        unsafe fn from_result(hr: HResult, raw: Object) -> Option<Self> {
            let raw = NonNull::new(raw)?;
            let vtable = NonNull::new(unsafe { *raw.as_ptr().cast::<*mut V>() })?;
            let value = Self { raw, vtable };
            check(hr)?; // Release even a non-null output accompanying a failure.
            Some(value)
        }

        fn table(&self) -> &V {
            unsafe { self.vtable.as_ref() }
        }

        fn raw(&self) -> Object {
            self.raw.as_ptr()
        }

        unsafe fn query(raw: Object, iid: &Guid) -> Option<Self> {
            let raw = NonNull::new(raw)?;
            let table = NonNull::new(unsafe { *raw.as_ptr().cast::<*mut UnknownVtable>() })?;
            let query = unsafe { table.as_ref() }.query_interface?;
            let mut result = ptr::null_mut();
            let hr = unsafe { query(raw.as_ptr(), iid, &mut result) };
            unsafe { Self::from_result(hr, result) }
        }
    }

    impl<V> Drop for ComPtr<V> {
        fn drop(&mut self) {
            // Every vtable above begins with IUnknown.
            let table = unsafe { self.vtable.cast::<UnknownVtable>().as_ref() };
            if let Some(release) = table.release {
                unsafe { release(self.raw()) };
            }
        }
    }

    #[repr(C)]
    struct ButtonHandler {
        vtable: &'static HandlerVtable,
        references: AtomicU32,
        active: AtomicBool,
        on_command: Box<dyn Fn(MediaCommand) + Send + Sync>,
    }

    impl ButtonHandler {
        const VTABLE: HandlerVtable = HandlerVtable {
            _base: UnknownVtable {
                query_interface: Some(Self::query),
                add_ref: Some(Self::add_ref),
                release: Some(Self::release),
            },
            _invoke: Self::invoke,
        };

        fn create<F>(on_command: F) -> Option<ComPtr<HandlerVtable>>
        where
            F: Fn(MediaCommand) + Send + Sync + 'static,
        {
            let handler = Box::new(Self {
                vtable: &Self::VTABLE,
                references: AtomicU32::new(1),
                active: AtomicBool::new(false),
                on_command: Box::new(on_command),
            });
            unsafe { ComPtr::from_result(0, Box::into_raw(handler).cast()) }
        }

        unsafe extern "system" fn query(
            this: Object,
            iid: *const Guid,
            result: *mut Object,
        ) -> HResult {
            if result.is_null() {
                return E_POINTER;
            }
            unsafe { *result = ptr::null_mut() };
            if this.is_null() || iid.is_null() {
                return E_POINTER;
            }
            let iid = unsafe { &*iid };
            if *iid != IID_UNKNOWN && *iid != IID_HANDLER && *iid != IID_AGILE {
                return E_NOINTERFACE;
            }
            unsafe { Self::add_ref(this) };
            unsafe { *result = this };
            0
        }

        unsafe extern "system" fn add_ref(this: Object) -> u32 {
            let Some(handler) = (unsafe { this.cast::<Self>().as_ref() }) else {
                return 0;
            };
            handler.references.fetch_add(1, Ordering::Relaxed) + 1
        }

        unsafe extern "system" fn release(this: Object) -> u32 {
            let Some(handler) = (unsafe { this.cast::<Self>().as_ref() }) else {
                return 0;
            };
            let remaining = handler.references.fetch_sub(1, Ordering::Release) - 1;
            if remaining == 0 {
                fence(Ordering::Acquire);
                // Neither user callbacks nor their destructors may unwind into COM.
                let _ = catch_unwind(AssertUnwindSafe(|| unsafe {
                    drop(Box::from_raw(this.cast::<Self>()));
                }));
            }
            remaining
        }

        unsafe extern "system" fn invoke(this: Object, sender: Object, args: Object) -> HResult {
            let Some(handler) = (unsafe { this.cast::<Self>().as_ref() }) else {
                return E_POINTER;
            };
            if sender.is_null() || args.is_null() {
                return E_POINTER;
            }
            if !handler.active.load(Ordering::Acquire) {
                return 0;
            }
            let Some(args) = (unsafe { ComPtr::<ButtonArgsVtable>::query(args, &IID_BUTTON_ARGS) })
            else {
                return 0;
            };
            let Some(get_button) = args.table().get_button else {
                return 0;
            };
            let mut button = -1;
            if check(unsafe { get_button(args.raw(), &mut button) }).is_none() {
                return 0;
            }
            if let Some(command) = button_command(button) {
                if handler.active.load(Ordering::Acquire)
                    && catch_unwind(AssertUnwindSafe(|| (handler.on_command)(command))).is_err()
                {
                    return E_FAIL;
                }
            }
            0
        }
    }

    struct State {
        music: ComPtr<MusicVtable>,
        updater: ComPtr<UpdaterVtable>,
        controls: ComPtr<ControlsVtable>,
        handler: ComPtr<HandlerVtable>,
        token: Option<i64>,
        last_status: Option<i32>,
        last_metadata: Option<Metadata>,
        // Last to drop: COM objects must be released before uninitializing WinRT
        // and unloading DLLs. Rc also keeps the public handle on its UI thread.
        apartment: Apartment,
    }

    impl State {
        unsafe fn start<F>(on_command: F) -> Option<Self>
        where
            F: Fn(MediaCommand) + Send + Sync + 'static,
        {
            let api = Rc::new(unsafe { Api::load() }?);
            let window = unsafe { api.window() }?;
            let apartment = unsafe { Apartment::initialize(Rc::clone(&api)) }?;
            let class: Vec<u16> = "Windows.Media.SystemMediaTransportControls"
                .encode_utf16()
                .collect();
            let class = unsafe { HString::new(&api, &class) }?;
            let mut result = ptr::null_mut();
            let hr = unsafe { (api.activation_factory)(class.raw, &IID_INTEROP, &mut result) };
            let factory = unsafe { ComPtr::<InteropVtable>::from_result(hr, result) }?;
            result = ptr::null_mut();
            let hr = unsafe {
                (factory.table().get_for_window?)(
                    factory.raw(),
                    window.as_ptr(),
                    &IID_CONTROLS,
                    &mut result,
                )
            };
            let controls = unsafe { ComPtr::<ControlsVtable>::from_result(hr, result) }?;
            // Release startup temporaries before Apartment moves into State;
            // subsequent setup failures must not uninitialize COM before them.
            drop(factory);
            drop(class);
            result = ptr::null_mut();
            let hr = unsafe { (controls.table().get_updater?)(controls.raw(), &mut result) };
            let updater = unsafe { ComPtr::<UpdaterVtable>::from_result(hr, result) }?;
            check(unsafe { (updater.table().set_type?)(updater.raw(), 1) })?; // Music
            result = ptr::null_mut();
            let hr = unsafe { (updater.table().get_music?)(updater.raw(), &mut result) };
            let music = unsafe { ComPtr::<MusicVtable>::from_result(hr, result) }?;
            let mut state = Self {
                music,
                updater,
                controls,
                handler: ButtonHandler::create(on_command)?,
                token: None,
                last_status: None,
                last_metadata: None,
                apartment,
            };
            let table = state.controls.table();
            for setter in [
                table.set_play,
                table.set_pause,
                table.set_next,
                table.set_previous,
                table.set_stop,
            ] {
                check(unsafe { (setter?)(state.controls.raw(), 1) })?;
            }
            let stopped = playback_status("Stopped");
            check(unsafe { (table.set_status?)(state.controls.raw(), stopped) })?;
            let mut token = 0;
            check(unsafe {
                (table.add_button?)(state.controls.raw(), state.handler.raw(), &mut token)
            })?;
            // Zero is also a valid event token; track registration separately.
            state.token = Some(token);
            check(unsafe { (table.set_enabled?)(state.controls.raw(), 1) })?;
            unsafe { &*state.handler.raw().cast::<ButtonHandler>() }
                .active
                .store(true, Ordering::Release);
            state.last_status = Some(stopped);
            Some(state)
        }

        unsafe fn update(&mut self, snapshot: SmtcSnapshot) -> Option<()> {
            let status = playback_status(snapshot.status);
            if self.last_status != Some(status) {
                check(unsafe { (self.controls.table().set_status?)(self.controls.raw(), status) })?;
                self.last_status = Some(status);
            }
            if let Some(metadata) = changed_metadata(self.last_metadata.as_ref(), &snapshot) {
                let api = &self.apartment.api;
                let title = unsafe { HString::new(api, &metadata.title) }?;
                let artist = unsafe { HString::new(api, &metadata.artist) }?;
                check(unsafe { (self.music.table().set_title?)(self.music.raw(), title.raw) })?;
                check(unsafe { (self.music.table().set_artist?)(self.music.raw(), artist.raw) })?;
                check(unsafe { (self.updater.table().update?)(self.updater.raw()) })?;
                self.last_metadata = Some(metadata);
            }
            Some(())
        }
    }

    impl Drop for State {
        fn drop(&mut self) {
            unsafe { &*self.handler.raw().cast::<ButtonHandler>() }
                .active
                .store(false, Ordering::Release);
            let table = self.controls.table();
            // Cleanup is best effort: a destroyed HWND can make any call fail.
            // Still release every reference and balance RoInitialize afterwards.
            if let Some(token) = self.token.take() {
                if let Some(remove) = table.remove_button {
                    let _ = check(unsafe { remove(self.controls.raw(), token) });
                }
            }
            if let Some(set_status) = table.set_status {
                let _ =
                    check(unsafe { set_status(self.controls.raw(), playback_status("Stopped")) });
            }
            if let Some(set_enabled) = table.set_enabled {
                let _ = check(unsafe { set_enabled(self.controls.raw(), 0) });
            }
            if let Some(clear) = self.updater.table().clear {
                if check(unsafe { clear(self.updater.raw()) }).is_some() {
                    if let Some(update) = self.updater.table().update {
                        let _ = check(unsafe { update(self.updater.raw()) });
                    }
                }
            }
        }
    }

    pub struct SmtcHandle {
        state: RefCell<Option<State>>,
    }

    impl SmtcHandle {
        /// Start after showing the main window, on its UI thread.
        pub fn start<F>(on_command: F) -> Self
        where
            F: Fn(crate::remote::MediaCommand) + Send + Sync + 'static,
        {
            Self {
                state: RefCell::new(unsafe { State::start(on_command) }),
            }
        }

        pub fn update(&self, snapshot: SmtcSnapshot) {
            // A reentrant UI update is harmless, rather than a RefCell panic.
            if let Ok(mut state) = self.state.try_borrow_mut() {
                if let Some(state) = state.as_mut() {
                    let _ = unsafe { state.update(snapshot) };
                }
            }
        }

        pub fn shutdown(&mut self) {
            drop(self.state.get_mut().take());
        }
    }
}

pub use imp::SmtcHandle;

impl Drop for SmtcHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::helpers::*;
    use super::{SmtcHandle, SmtcSnapshot};
    use crate::remote::MediaCommand;

    fn snapshot() -> SmtcSnapshot {
        SmtcSnapshot {
            status: "Playing",
            title: "Nightcall".into(),
            artist: "Kavinsky".into(),
        }
    }

    #[test]
    fn playback_status_uses_winrt_values_and_stops_unknown_states() {
        assert_eq!(playback_status("Playing"), 3);
        assert_eq!(playback_status(" paused \n"), 4);
        for status in ["Stopped", "stopped", "", "Buffering", "unknown"] {
            assert_eq!(playback_status(status), 2);
        }
    }

    #[test]
    fn buttons_dispatch_only_supported_commands() {
        for (button, command) in [
            (0, MediaCommand::Play),
            (1, MediaCommand::Pause),
            (2, MediaCommand::Stop),
            (6, MediaCommand::Next),
            (7, MediaCommand::Previous),
        ] {
            assert_eq!(button_command(button), Some(command));
        }
        for button in [i32::MIN, -1, 3, 4, 5, 8, 9, i32::MAX] {
            assert_eq!(button_command(button), None);
        }
    }

    #[test]
    fn utf16_preserves_unicode_and_never_splits_surrogate_pairs() {
        let text = "A🎵שירé";
        assert_eq!(
            utf16_truncated(text, 100),
            text.encode_utf16().collect::<Vec<_>>()
        );
        for limit in 0..=10 {
            let encoded = utf16_truncated(text, limit);
            assert!(encoded.len() <= limit);
            let decoded = String::from_utf16(&encoded).expect("complete UTF-16 characters");
            assert!(text.starts_with(&decoded));
        }
        assert_eq!(utf16_truncated(text, 2), vec![u16::from(b'A')]);
        assert_eq!(
            String::from_utf16(&utf16_truncated(text, 3)).unwrap(),
            "A🎵"
        );
        assert!(utf16_truncated("🎵", 1).is_empty());
        assert!(utf16_truncated("", 0).is_empty());
        assert_eq!(utf16_truncated("a\0b", 3), vec![97, 32, 98]);
    }

    #[test]
    fn metadata_deduplicates_title_and_artist_independently_of_status() {
        let mut snapshot = snapshot();
        let sent = changed_metadata(None, &snapshot).expect("initial metadata");
        assert!(changed_metadata(Some(&sent), &snapshot).is_none());
        snapshot.status = "Paused";
        assert!(changed_metadata(Some(&sent), &snapshot).is_none());
        snapshot.title.push('!');
        assert!(changed_metadata(Some(&sent), &snapshot).is_some());
        snapshot.title = "Nightcall".into();
        snapshot.artist.clear();
        assert!(changed_metadata(Some(&sent), &snapshot).is_some());
        // Preparing a failed send never changes the last successful metadata.
        assert!(changed_metadata(Some(&sent), &snapshot).is_some());
        let sent = changed_metadata(Some(&sent), &snapshot).unwrap();
        assert!(changed_metadata(Some(&sent), &snapshot).is_none());
    }

    #[test]
    fn metadata_compares_bounded_display_text_and_allows_empty_fields() {
        let mut snapshot = snapshot();
        snapshot.title = "🎵".repeat(MAX_METADATA_UNITS);
        snapshot.artist.clear();
        let sent = changed_metadata(None, &snapshot).unwrap();
        assert_eq!(sent.title.len(), MAX_METADATA_UNITS);
        assert!(String::from_utf16(&sent.title).is_ok());
        assert!(sent.artist.is_empty());
        snapshot.title.push_str("unseen suffix");
        assert!(changed_metadata(Some(&sent), &snapshot).is_none());
        snapshot.title.clear();
        let empty = changed_metadata(Some(&sent), &snapshot).unwrap();
        assert!(empty.title.is_empty());
        assert!(empty.artist.is_empty());
    }

    #[test]
    fn handle_without_a_window_accepts_updates_and_repeated_shutdown() {
        // Rust test threads do not own UI windows, including on Windows CI.
        let mut handle = SmtcHandle::start(|_| panic!("no window means no media events"));
        handle.update(snapshot());
        handle.shutdown();
        handle.shutdown();
        handle.update(snapshot());
        drop(handle);
    }

    #[cfg(not(windows))]
    #[test]
    fn non_windows_handle_is_zero_sized_and_does_not_retain_the_callback() {
        use std::sync::Arc;
        assert_eq!(std::mem::size_of::<SmtcHandle>(), 0);
        let captured = Arc::new(());
        let copy = Arc::clone(&captured);
        let handle = SmtcHandle::start(move |_| {
            let _ = &copy;
        });
        assert_eq!(Arc::strong_count(&captured), 1);
        drop(handle);
    }
}
