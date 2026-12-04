//! Reusable native OS file drag-and-drop (`CF_HDROP` multi-file `DoDragDrop` + safe incoming
//! `IDropTarget` and deferred HWND subclass bridge on Windows).

use std::path::PathBuf;

/// Encodes one or more paths as a double-null-terminated UTF-16LE `DROPFILES` file list.
pub fn encode_hdrop_paths(paths: &[PathBuf]) -> Result<Vec<u16>, String> {
    if paths.is_empty() {
        return Err("Cannot build CF_HDROP payload from an empty file list".to_string());
    }
    let mut wide: Vec<u16> = Vec::new();
    for path in paths {
        let s = path.as_os_str();
        if s.is_empty() {
            return Err("Empty path in CF_HDROP payload".to_string());
        }
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStrExt;
            wide.extend(s.encode_wide());
        }
        #[cfg(not(windows))]
        {
            wide.extend(s.to_string_lossy().encode_utf16());
        }
        wide.push(0);
    }
    wide.push(0); // Double null-terminator required by DROPFILES
    Ok(wide)
}

/// Validates that all paths exist as readable non-temporary files and strips Windows `\\?\` prefixes.
pub fn validate_draggable_files(paths: &[PathBuf]) -> Result<Vec<PathBuf>, String> {
    if paths.is_empty() {
        return Err("No files provided for drag".to_string());
    }
    let mut resolved = Vec::with_capacity(paths.len());
    for p in paths {
        let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if p.extension().and_then(|e| e.to_str()) == Some("tmp") || name.contains(".tmp.") {
            return Err(format!(
                "Refusing to drag temporary/incomplete file: {}",
                p.display()
            ));
        }
        if !p.exists() || !p.is_file() {
            return Err(format!("Target drag file does not exist: {}", p.display()));
        }
        std::fs::File::open(p).map_err(|e| {
            format!(
                "Target drag file is locked or unreadable ({}): {e}",
                p.display()
            )
        })?;
        let canon = std::fs::canonicalize(p).unwrap_or_else(|_| p.clone());
        // Strip Windows \\?\ extended prefix so third-party DAWs accept CF_HDROP paths cleanly
        let s = canon.to_string_lossy();
        let cleaned = if let Some(stripped) = s.strip_prefix(r"\\?\") {
            PathBuf::from(stripped)
        } else {
            canon
        };
        resolved.push(cleaned);
    }
    Ok(resolved)
}

#[cfg(windows)]
mod win_dnd {
    use super::{encode_hdrop_paths, validate_draggable_files};
    use std::ffi::{c_void, OsString};
    use std::os::windows::ffi::OsStringExt;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use windows::Win32::Foundation::{
        GlobalFree, BOOL, DRAGDROP_S_CANCEL, DRAGDROP_S_DROP, DRAGDROP_S_USEDEFAULTCURSORS,
        DV_E_FORMATETC, E_NOTIMPL, HGLOBAL, HWND, LPARAM, LRESULT, OLE_E_ADVISENOTSUPPORTED,
        POINTL, WPARAM,
    };
    use windows::Win32::System::Com::{
        IAdviseSink, IDataObject, IDataObject_Impl, IEnumFORMATETC, DATADIR_GET,
        DVASPECT_CONTENT, FORMATETC, STGMEDIUM, STGMEDIUM_0, TYMED_HGLOBAL,
    };
    use windows::Win32::System::Memory::{
        GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE, GMEM_ZEROINIT,
    };
    use windows::Win32::System::Ole::{
        DoDragDrop, IDropSource, IDropSource_Impl, IDropTarget, IDropTarget_Impl, OleInitialize,
        OleUninitialize, RegisterDragDrop, ReleaseStgMedium, RevokeDragDrop, CF_HDROP, DROPEFFECT,
        DROPEFFECT_COPY, DROPEFFECT_NONE,
    };
    use windows::Win32::System::SystemServices::{MK_LBUTTON, MK_RBUTTON, MODIFIERKEYS_FLAGS};
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, GetKeyState, ReleaseCapture, VK_LBUTTON,
    };
    use windows::Win32::UI::Shell::{
        DefSubclassProc, DragQueryFileW, RemoveWindowSubclass, SHCreateStdEnumFmtEtc,
        SetWindowSubclass, DROPFILES, HDROP,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, FindWindowExW, GetClassNameW, GetParent, GetWindowThreadProcessId,
        PeekMessageW, PostMessageW, TranslateMessage, HWND_MESSAGE, MSG, PM_REMOVE, WM_APP,
        WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_NCDESTROY, WM_SETCURSOR, WM_TIMER,
    };
    use windows_core::{implement, w, HRESULT, PCWSTR};

    const WM_APP_START_FILE_DRAG: u32 = WM_APP + 0x41;
    const DND_SUBCLASS_ID: usize = 0x4F41_5344;

    struct StgMediumGuard(STGMEDIUM);

    impl Drop for StgMediumGuard {
        fn drop(&mut self) {
            unsafe {
                ReleaseStgMedium(&mut self.0);
            }
        }
    }

    #[implement(IDropSource)]
    struct PluginDropSource;

    impl IDropSource_Impl for PluginDropSource_Impl {
        fn QueryContinueDrag(
            &self,
            fescapepressed: BOOL,
            grfkeystate: MODIFIERKEYS_FLAGS,
        ) -> HRESULT {
            if fescapepressed.as_bool() || (grfkeystate.0 & MK_RBUTTON.0) != 0 {
                return DRAGDROP_S_CANCEL;
            }
            if (grfkeystate.0 & MK_LBUTTON.0) == 0 {
                return DRAGDROP_S_DROP;
            }
            windows::Win32::Foundation::S_OK
        }

        fn GiveFeedback(&self, _dweffect: DROPEFFECT) -> HRESULT {
            DRAGDROP_S_USEDEFAULTCURSORS
        }
    }

    #[implement(IDataObject)]
    pub(super) struct HdropDataObject {
        pub(super) paths: Vec<PathBuf>,
    }

    impl HdropDataObject {
        pub(super) fn hdrop_format() -> FORMATETC {
            FORMATETC {
                cfFormat: CF_HDROP.0,
                ptd: std::ptr::null_mut(),
                dwAspect: DVASPECT_CONTENT.0,
                lindex: -1,
                tymed: TYMED_HGLOBAL.0 as u32,
            }
        }

        fn build_hdrop_hglobal(&self) -> windows_core::Result<HGLOBAL> {
            let wide = encode_hdrop_paths(&self.paths)
                .map_err(|_| windows_core::Error::from(DV_E_FORMATETC))?;
            let header_size = std::mem::size_of::<DROPFILES>();
            let total_bytes = header_size + wide.len() * std::mem::size_of::<u16>();

            unsafe {
                let hmem = GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, total_bytes)?;
                let ptr = GlobalLock(hmem) as *mut u8;
                if ptr.is_null() {
                    let _ = GlobalFree(hmem);
                    return Err(windows_core::Error::from(DV_E_FORMATETC));
                }
                let dropfiles = DROPFILES {
                    pFiles: header_size as u32,
                    pt: Default::default(),
                    fNC: BOOL(0),
                    fWide: BOOL(1),
                };
                std::ptr::write(ptr as *mut DROPFILES, dropfiles);
                std::ptr::copy_nonoverlapping(
                    wide.as_ptr() as *const u8,
                    ptr.add(header_size),
                    wide.len() * std::mem::size_of::<u16>(),
                );
                let _ = GlobalUnlock(hmem);
                Ok(hmem)
            }
        }
    }

    impl IDataObject_Impl for HdropDataObject_Impl {
        fn GetData(&self, pformatetcin: *const FORMATETC) -> windows_core::Result<STGMEDIUM> {
            if pformatetcin.is_null() {
                return Err(windows_core::Error::from(DV_E_FORMATETC));
            }
            let fmt = unsafe { &*pformatetcin };
            if fmt.cfFormat != CF_HDROP.0 || (fmt.tymed & (TYMED_HGLOBAL.0 as u32)) == 0 {
                return Err(windows_core::Error::from(DV_E_FORMATETC));
            }
            let hglobal = self.build_hdrop_hglobal()?;
            Ok(STGMEDIUM {
                tymed: TYMED_HGLOBAL.0 as u32,
                u: STGMEDIUM_0 { hGlobal: hglobal },
                pUnkForRelease: std::mem::ManuallyDrop::new(None),
            })
        }

        fn GetDataHere(
            &self,
            _pformatetc: *const FORMATETC,
            _pmedium: *mut STGMEDIUM,
        ) -> windows_core::Result<()> {
            Err(windows_core::Error::from(E_NOTIMPL))
        }

        fn QueryGetData(&self, pformatetc: *const FORMATETC) -> HRESULT {
            if pformatetc.is_null() {
                return DV_E_FORMATETC;
            }
            let fmt = unsafe { &*pformatetc };
            if fmt.cfFormat == CF_HDROP.0 && (fmt.tymed & (TYMED_HGLOBAL.0 as u32)) != 0 {
                windows::Win32::Foundation::S_OK
            } else {
                DV_E_FORMATETC
            }
        }

        fn GetCanonicalFormatEtc(
            &self,
            _pformatectin: *const FORMATETC,
            pformatetcout: *mut FORMATETC,
        ) -> HRESULT {
            if !pformatetcout.is_null() {
                unsafe {
                    (*pformatetcout).ptd = std::ptr::null_mut();
                }
            }
            windows::Win32::Foundation::DATA_S_SAMEFORMATETC
        }

        fn SetData(
            &self,
            _pformatetc: *const FORMATETC,
            _pmedium: *const STGMEDIUM,
            _frelease: BOOL,
        ) -> windows_core::Result<()> {
            Err(windows_core::Error::from(E_NOTIMPL))
        }

        fn EnumFormatEtc(&self, dwdirection: u32) -> windows_core::Result<IEnumFORMATETC> {
            if dwdirection != DATADIR_GET.0 as u32 {
                return Err(windows_core::Error::from(E_NOTIMPL));
            }
            let fmt = HdropDataObject::hdrop_format();
            unsafe { SHCreateStdEnumFmtEtc(&[fmt]) }
        }

        fn DAdvise(
            &self,
            _pformatetc: *const FORMATETC,
            _advf: u32,
            _padvsink: Option<&IAdviseSink>,
        ) -> windows_core::Result<u32> {
            Err(windows_core::Error::from(OLE_E_ADVISENOTSUPPORTED))
        }

        fn DUnadvise(&self, _dwconnection: u32) -> windows_core::Result<()> {
            Err(windows_core::Error::from(OLE_E_ADVISENOTSUPPORTED))
        }

        fn EnumDAdvise(
            &self,
        ) -> windows_core::Result<windows::Win32::System::Com::IEnumSTATDATA> {
            Err(windows_core::Error::from(OLE_E_ADVISENOTSUPPORTED))
        }
    }

    pub(super) fn extract_hdrop_paths_from_data_object(data_obj: &IDataObject) -> Vec<PathBuf> {
        let fmt = HdropDataObject::hdrop_format();
        let Ok(medium) = (unsafe { data_obj.GetData(&fmt) }) else {
            return Vec::new();
        };
        let guard = StgMediumGuard(medium);
        if (guard.0.tymed & (TYMED_HGLOBAL.0 as u32)) == 0 {
            return Vec::new();
        }
        unsafe {
            let hglobal = guard.0.u.hGlobal;
            if hglobal.0.is_null() {
                return Vec::new();
            }
            let hdrop = HDROP(hglobal.0);
            let count = DragQueryFileW(hdrop, u32::MAX, None);
            if count == 0 || count == u32::MAX {
                return Vec::new();
            }
            let mut paths = Vec::with_capacity(count as usize);
            for idx in 0..count {
                let len = DragQueryFileW(hdrop, idx, None);
                if len == 0 {
                    continue;
                }
                let mut buf = vec![0u16; len as usize + 1];
                let copied = DragQueryFileW(hdrop, idx, Some(&mut buf));
                if copied > 0 {
                    paths.push(OsString::from_wide(&buf[..copied as usize]).into());
                }
            }
            paths
        }
    }

    pub(super) struct DndBridgeState {
        pub(super) hwnd: isize,
        pub(super) pending_outgoing: Mutex<Option<Vec<PathBuf>>>,
        pub(super) pending_incoming: Mutex<Vec<Vec<PathBuf>>>,
        pub(super) last_drag_error: Mutex<Option<String>>,
        pub(super) drag_in_progress: AtomicBool,
        pub(super) post_drag_egui_reset: AtomicBool,
        pub(super) suppress_next_lbutton_up: AtomicBool,
        pub(super) drop_target_installed: AtomicBool,
        pub(super) subclass_active: AtomicBool,
    }

    impl DndBridgeState {
        pub(super) fn new(hwnd: isize) -> Arc<Self> {
            Arc::new(Self {
                hwnd,
                pending_outgoing: Mutex::new(None),
                pending_incoming: Mutex::new(Vec::new()),
                last_drag_error: Mutex::new(None),
                drag_in_progress: AtomicBool::new(false),
                post_drag_egui_reset: AtomicBool::new(false),
                suppress_next_lbutton_up: AtomicBool::new(false),
                drop_target_installed: AtomicBool::new(false),
                subclass_active: AtomicBool::new(false),
            })
        }
    }

    #[implement(IDropTarget)]
    pub(super) struct SafeFileDropTarget {
        pub(super) state: Arc<DndBridgeState>,
        pub(super) accepts_files: AtomicBool,
    }

    impl IDropTarget_Impl for SafeFileDropTarget_Impl {
        fn DragEnter(
            &self,
            pdataobj: Option<&IDataObject>,
            _grfkeystate: MODIFIERKEYS_FLAGS,
            _pt: &POINTL,
            pdweffect: *mut DROPEFFECT,
        ) -> windows_core::Result<()> {
            if self.state.drag_in_progress.load(Ordering::Acquire) {
                self.accepts_files.store(false, Ordering::Release);
                if !pdweffect.is_null() {
                    unsafe {
                        *pdweffect = DROPEFFECT_NONE;
                    }
                }
                return Ok(());
            }

            let accepts = pdataobj.is_some_and(|obj| unsafe {
                obj.QueryGetData(&HdropDataObject::hdrop_format()) == windows::Win32::Foundation::S_OK
            });
            self.accepts_files.store(accepts, Ordering::Release);
            if !pdweffect.is_null() {
                unsafe {
                    *pdweffect = if accepts {
                        DROPEFFECT_COPY
                    } else {
                        DROPEFFECT_NONE
                    };
                }
            }
            Ok(())
        }

        fn DragOver(
            &self,
            _grfkeystate: MODIFIERKEYS_FLAGS,
            _pt: &POINTL,
            pdweffect: *mut DROPEFFECT,
        ) -> windows_core::Result<()> {
            let allow = !self.state.drag_in_progress.load(Ordering::Acquire)
                && self.accepts_files.load(Ordering::Acquire);
            if !pdweffect.is_null() {
                unsafe {
                    *pdweffect = if allow { DROPEFFECT_COPY } else { DROPEFFECT_NONE };
                }
            }
            Ok(())
        }

        fn DragLeave(&self) -> windows_core::Result<()> {
            self.accepts_files.store(false, Ordering::Release);
            Ok(())
        }

        fn Drop(
            &self,
            pdataobj: Option<&IDataObject>,
            _grfkeystate: MODIFIERKEYS_FLAGS,
            _pt: &POINTL,
            pdweffect: *mut DROPEFFECT,
        ) -> windows_core::Result<()> {
            self.accepts_files.store(false, Ordering::Release);
            if self.state.drag_in_progress.load(Ordering::Acquire) {
                if !pdweffect.is_null() {
                    unsafe {
                        *pdweffect = DROPEFFECT_NONE;
                    }
                }
                return Ok(());
            }

            let paths = pdataobj
                .map(extract_hdrop_paths_from_data_object)
                .unwrap_or_default();
            if paths.is_empty() {
                if !pdweffect.is_null() {
                    unsafe {
                        *pdweffect = DROPEFFECT_NONE;
                    }
                }
                return Ok(());
            }

            if let Ok(mut guard) = self.state.pending_incoming.lock() {
                guard.push(paths);
            }
            if !pdweffect.is_null() {
                unsafe {
                    *pdweffect = DROPEFFECT_COPY;
                }
            }
            Ok(())
        }
    }

    pub fn perform_ole_file_drag(paths: Vec<PathBuf>) -> Result<(), String> {
        unsafe {
            OleInitialize(None).map_err(|e| format!("OleInitialize failed: {e}"))?;
            let res = {
                let data_obj: IDataObject = HdropDataObject { paths }.into();
                let drop_src: IDropSource = PluginDropSource.into();
                let mut effect = DROPEFFECT(0);
                DoDragDrop(&data_obj, &drop_src, DROPEFFECT_COPY, &mut effect)
            };
            OleUninitialize();
            if res == DRAGDROP_S_DROP || res == DRAGDROP_S_CANCEL || res.is_ok() {
                Ok(())
            } else {
                Err(format!(
                    "DoDragDrop failed with HRESULT 0x{:08x}",
                    res.0 as u32
                ))
            }
        }
    }

    fn detach_subclass_once(hwnd: HWND, state: &DndBridgeState) {
        if state
            .subclass_active
            .compare_exchange(true, false, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            if state.drop_target_installed.swap(false, Ordering::AcqRel) {
                unsafe {
                    let _ = RevokeDragDrop(hwnd);
                }
            }
            unsafe {
                let _ = RemoveWindowSubclass(hwnd, Some(dnd_subclass_proc), DND_SUBCLASS_ID);
                Arc::decrement_strong_count(state as *const DndBridgeState);
            }
        }
    }

    pub(super) unsafe fn find_thread_ole_window() -> Option<HWND> {
        let tid = GetCurrentThreadId();
        let mut cur = HWND::default();
        while let Ok(h) = FindWindowExW(
            HWND_MESSAGE,
            cur,
            w!("OleMainThreadWndClass"),
            PCWSTR::null(),
        ) {
            if h.0.is_null() {
                break;
            }
            if GetWindowThreadProcessId(h, None) == tid {
                return Some(h);
            }
            cur = h;
        }
        None
    }

    pub(super) unsafe fn pump_ole_sta_messages() {
        let Some(ole_hwnd) = find_thread_ole_window() else {
            return;
        };
        let mut msg = MSG::default();
        for _ in 0..64 {
            if !PeekMessageW(&mut msg, ole_hwnd, 0, 0, PM_REMOVE).as_bool() {
                break;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    unsafe extern "system" fn dnd_subclass_proc(
        hwnd: HWND,
        umsg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
        _uidsubclass: usize,
        dwrefdata: usize,
    ) -> LRESULT {
        if dwrefdata == 0 {
            return DefSubclassProc(hwnd, umsg, wparam, lparam);
        }

        if umsg == WM_TIMER {
            let ptr = dwrefdata as *const DndBridgeState;
            Arc::increment_strong_count(ptr);
            let state = Arc::from_raw(ptr);

            if state.drag_in_progress.load(Ordering::Acquire) {
                return LRESULT(0);
            }
            pump_ole_sta_messages();
            return DefSubclassProc(hwnd, umsg, wparam, lparam);
        }

        if umsg == WM_SETCURSOR {
            let state = &*(dwrefdata as *const DndBridgeState);
            if state.drag_in_progress.load(Ordering::Acquire) {
                return LRESULT(1);
            }
            return DefSubclassProc(hwnd, umsg, wparam, lparam);
        }

        if matches!(umsg, WM_MOUSEMOVE | WM_LBUTTONDOWN | WM_LBUTTONUP) {
            let state = &*(dwrefdata as *const DndBridgeState);
            if state.drag_in_progress.load(Ordering::Acquire) {
                return LRESULT(0);
            }
            return DefSubclassProc(hwnd, umsg, wparam, lparam);
        }

        if umsg == WM_APP_START_FILE_DRAG {
            let ptr = dwrefdata as *const DndBridgeState;
            Arc::increment_strong_count(ptr);
            let state = Arc::from_raw(ptr);

            let maybe_paths = state
                .pending_outgoing
                .lock()
                .ok()
                .and_then(|mut g| g.take());
            let Some(paths) = maybe_paths else {
                return LRESULT(0);
            };

            let left_down = (GetKeyState(VK_LBUTTON.0 as i32) as u16 & 0x8000) != 0
                || (GetAsyncKeyState(VK_LBUTTON.0 as i32) as u16 & 0x8000) != 0;
            if !left_down {
                state.post_drag_egui_reset.store(true, Ordering::Release);
                return LRESULT(0);
            }

            if state.drag_in_progress.swap(true, Ordering::AcqRel) {
                return LRESULT(0);
            }

            let _ = ReleaseCapture();

            let drag_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                perform_ole_file_drag(paths)
            }));
            match drag_res {
                Ok(Ok(())) => {}
                Ok(Err(err)) => {
                    if let Ok(mut g) = state.last_drag_error.lock() {
                        *g = Some(err);
                    }
                }
                Err(_) => {
                    if let Ok(mut g) = state.last_drag_error.lock() {
                        *g = Some("Native Win32 DoDragDrop panicked".to_string());
                    }
                }
            }

            state.drag_in_progress.store(false, Ordering::Release);
            pump_ole_sta_messages();
            state.post_drag_egui_reset.store(true, Ordering::Release);
            state.suppress_next_lbutton_up.store(true, Ordering::Release);
            let _ = PostMessageW(hwnd, WM_LBUTTONUP, WPARAM(0), LPARAM(0));
            return LRESULT(0);
        }

        if umsg == WM_NCDESTROY {
            let ptr = dwrefdata as *const DndBridgeState;
            Arc::increment_strong_count(ptr);
            let state = Arc::from_raw(ptr);
            detach_subclass_once(hwnd, &state);
            return DefSubclassProc(hwnd, umsg, wparam, lparam);
        }

        DefSubclassProc(hwnd, umsg, wparam, lparam)
    }

    pub struct WindowDndBridge {
        pub(super) state: Arc<DndBridgeState>,
    }

    impl WindowDndBridge {
        pub fn attach(hwnd: isize) -> Result<Self, String> {
            if hwnd == 0 {
                return Err("Cannot attach Win32 DnD bridge to null HWND".to_string());
            }
            let state = DndBridgeState::new(hwnd);
            let raw_state = Arc::into_raw(Arc::clone(&state));
            let ok = unsafe {
                SetWindowSubclass(
                    HWND(hwnd as *mut c_void),
                    Some(dnd_subclass_proc),
                    DND_SUBCLASS_ID,
                    raw_state as usize,
                )
            };
            if !ok.as_bool() {
                unsafe {
                    drop(Arc::from_raw(raw_state));
                }
                return Err("SetWindowSubclass failed for native DnD bridge".to_string());
            }
            state.subclass_active.store(true, Ordering::Release);
            Ok(Self { state })
        }

        pub fn ensure_clean_drop_target(&self) {
            if self
                .state
                .drop_target_installed
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                return;
            }
            let hwnd = HWND(self.state.hwnd as *mut c_void);
            unsafe {
                if let Ok(parent) = GetParent(hwnd) {
                    if !parent.0.is_null() {
                        let mut cls = [0u16; 64];
                        let len = GetClassNameW(parent, &mut cls);
                        if len > 0 {
                            let cls_name = String::from_utf16_lossy(&cls[..len as usize]);
                            if cls_name.starts_with("Baseview-") {
                                let _ = RevokeDragDrop(parent);
                            }
                        }
                    }
                }
                let _ = RevokeDragDrop(hwnd);
                let drop_target: IDropTarget = SafeFileDropTarget {
                    state: Arc::clone(&self.state),
                    accepts_files: AtomicBool::new(false),
                }
                .into();
                if let Err(err) = RegisterDragDrop(hwnd, &drop_target) {
                    self.state
                        .drop_target_installed
                        .store(false, Ordering::Release);
                    if let Ok(mut g) = self.state.last_drag_error.lock() {
                        *g = Some(format!("RegisterDragDrop failed: {err}"));
                    }
                }
            }
        }

        pub fn schedule_outgoing_drag(&self, paths: Vec<PathBuf>) -> Result<(), String> {
            let validated = validate_draggable_files(&paths)?;
            if self.state.drag_in_progress.load(Ordering::Acquire) {
                return Ok(());
            }
            if let Ok(mut g) = self.state.pending_outgoing.lock() {
                *g = Some(validated);
            }
            let hwnd = HWND(self.state.hwnd as *mut c_void);
            unsafe {
                PostMessageW(hwnd, WM_APP_START_FILE_DRAG, WPARAM(0), LPARAM(0))
                    .map_err(|e| format!("Failed to schedule deferred DoDragDrop: {e}"))?;
            }
            Ok(())
        }

        pub fn drain_incoming_drops(&self) -> Vec<Vec<PathBuf>> {
            self.state
                .pending_incoming
                .lock()
                .map(|mut g| std::mem::take(&mut *g))
                .unwrap_or_default()
        }

        pub fn take_last_drag_error(&self) -> Option<String> {
            self.state
                .last_drag_error
                .lock()
                .ok()
                .and_then(|mut g| g.take())
        }

        pub fn take_post_drag_egui_reset(&self) -> bool {
            self.state
                .post_drag_egui_reset
                .swap(false, Ordering::AcqRel)
        }

        pub fn take_suppress_lbutton_up(&self) -> bool {
            self.state
                .suppress_next_lbutton_up
                .swap(false, Ordering::AcqRel)
        }

        pub fn is_dragging_out(&self) -> bool {
            self.state.drag_in_progress.load(Ordering::Acquire)
        }
    }

    impl Drop for WindowDndBridge {
        fn drop(&mut self) {
            let hwnd = HWND(self.state.hwnd as *mut c_void);
            detach_subclass_once(hwnd, &self.state);
        }
    }
}

#[cfg(windows)]
pub use win_dnd::WindowDndBridge;

#[cfg(not(windows))]
pub struct WindowDndBridge;

#[cfg(not(windows))]
impl WindowDndBridge {
    pub fn attach(_hwnd: isize) -> Result<Self, String> {
        Ok(Self)
    }

    pub fn ensure_clean_drop_target(&self) {}

    pub fn schedule_outgoing_drag(&self, paths: Vec<PathBuf>) -> Result<(), String> {
        let _ = validate_draggable_files(&paths)?;
        Err("Native Win32 CF_HDROP drag is only supported on Windows.".to_string())
    }

    pub fn drain_incoming_drops(&self) -> Vec<Vec<PathBuf>> {
        Vec::new()
    }

    pub fn take_last_drag_error(&self) -> Option<String> {
        None
    }

    pub fn take_post_drag_egui_reset(&self) -> bool {
        false
    }

    pub fn take_suppress_lbutton_up(&self) -> bool {
        false
    }

    pub fn is_dragging_out(&self) -> bool {
        false
    }
}

/// Initiates a native OS drag-and-drop operation for one or more files.
///
/// NOTE: Windowed UI editors must prefer [`WindowDndBridge::schedule_outgoing_drag`] after
/// frame presentation so `DoDragDrop` never re-enters an active frame borrow.
pub fn start_native_file_drag(paths: &[PathBuf]) -> Result<(), String> {
    let validated = validate_draggable_files(paths)?;

    #[cfg(windows)]
    {
        win_dnd::perform_ole_file_drag(validated)
    }

    #[cfg(not(windows))]
    {
        let _ = validated;
        Err("Native Win32 CF_HDROP drag is only supported on Windows.".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_multi_file_double_null_terminated_utf16_hdrop_list() {
        let paths = vec![
            PathBuf::from("sessions/test/drums.wav"),
            PathBuf::from("sessions/test/bass.wav"),
        ];
        let utf16 = encode_hdrop_paths(&paths).expect("valid multi-file path list");
        assert!(utf16.ends_with(&[0, 0]));
        let interior_nulls = utf16.iter().filter(|&&u| u == 0).count();
        assert_eq!(interior_nulls, 3);
    }

    #[test]
    fn rejects_empty_hdrop_path_list() {
        assert!(encode_hdrop_paths(&[]).is_err());
        assert!(validate_draggable_files(&[]).is_err());
    }

    #[test]
    fn validates_existing_files_strips_extended_prefix_and_rejects_tmp_or_dir() {
        assert!(validate_draggable_files(&[PathBuf::from("sessions/missing_track.wav")]).is_err());

        let dir = std::env::temp_dir().join("open_audio_dnd_test_dir");
        let _ = std::fs::create_dir_all(&dir);
        let dir_res = validate_draggable_files(std::slice::from_ref(&dir));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(dir_res.is_err());

        let tmp = std::env::temp_dir().join("open_audio_dnd_incomplete.tmp.wav");
        std::fs::write(&tmp, b"partial").expect("write tmp");
        let tmp_res = validate_draggable_files(std::slice::from_ref(&tmp));
        let _ = std::fs::remove_file(&tmp);
        assert!(tmp_res.is_err());

        let ext_tmp = std::env::temp_dir().join("open_audio_dnd_incomplete.tmp");
        std::fs::write(&ext_tmp, b"partial").expect("write .tmp");
        let ext_tmp_res = validate_draggable_files(std::slice::from_ref(&ext_tmp));
        let _ = std::fs::remove_file(&ext_tmp);
        assert!(ext_tmp_res.is_err());

        let valid = std::env::temp_dir().join("open_audio_dnd_valid_stem.wav");
        std::fs::write(&valid, b"RIFF").expect("write valid wav");
        let ok = validate_draggable_files(std::slice::from_ref(&valid)).expect("valid file should pass");
        let _ = std::fs::remove_file(&valid);
        assert_eq!(ok.len(), 1);
        assert!(!ok[0].to_string_lossy().starts_with(r"\\?\"));
    }

    #[cfg(windows)]
    #[test]
    fn com_hdrop_data_object_and_drop_target_roundtrip_without_crash() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;
        use windows::Win32::Foundation::{POINTL, S_OK};
        use windows::Win32::System::Com::{IDataObject, DATADIR_GET, DATADIR_SET};
        use windows::Win32::System::Ole::{
            IDropTarget, DROPEFFECT_COPY, DROPEFFECT_NONE,
        };
        use windows::Win32::System::SystemServices::MODIFIERKEYS_FLAGS;

        let f1 = std::env::temp_dir().join("open_audio_com_roundtrip_1.wav");
        let f2 = std::env::temp_dir().join("open_audio_com_roundtrip_2.wav");
        std::fs::write(&f1, b"RIFF1").expect("write f1");
        std::fs::write(&f2, b"RIFF2").expect("write f2");
        let validated = validate_draggable_files(&[f1.clone(), f2.clone()]).expect("validate");

        let data_obj: IDataObject = win_dnd::HdropDataObject {
            paths: validated.clone(),
        }
        .into();

        unsafe {
            assert_eq!(
                data_obj.QueryGetData(&win_dnd::HdropDataObject::hdrop_format()),
                S_OK
            );
            assert!(data_obj.EnumFormatEtc(DATADIR_GET.0 as u32).is_ok());
            assert!(data_obj.EnumFormatEtc(DATADIR_SET.0 as u32).is_err());
        }

        let extracted = win_dnd::extract_hdrop_paths_from_data_object(&data_obj);
        assert_eq!(extracted, validated);

        let state = win_dnd::DndBridgeState::new(0);
        let target: IDropTarget = win_dnd::SafeFileDropTarget {
            state: Arc::clone(&state),
            accepts_files: AtomicBool::new(false),
        }
        .into();

        // When not dragging out, external CF_HDROP drop is accepted cleanly and queued
        let pt = POINTL { x: 10, y: 20 };
        let mut eff = DROPEFFECT_NONE;
        unsafe {
            target
                .DragEnter(Some(&data_obj), MODIFIERKEYS_FLAGS(0), pt, &mut eff)
                .expect("DragEnter");
            assert_eq!(eff, DROPEFFECT_COPY);
            target
                .DragOver(MODIFIERKEYS_FLAGS(0), pt, &mut eff)
                .expect("DragOver");
            assert_eq!(eff, DROPEFFECT_COPY);
            target
                .Drop(Some(&data_obj), MODIFIERKEYS_FLAGS(0), pt, &mut eff)
                .expect("Drop");
            assert_eq!(eff, DROPEFFECT_COPY);
        }
        let queued = std::mem::take(&mut *state.pending_incoming.lock().expect("lock"));
        assert_eq!(queued, vec![validated.clone()]);

        // Self-drop suppression while drag_in_progress == true
        state.drag_in_progress.store(true, Ordering::Release);
        eff = DROPEFFECT_COPY;
        unsafe {
            target
                .DragEnter(Some(&data_obj), MODIFIERKEYS_FLAGS(0), pt, &mut eff)
                .expect("DragEnter during self-drag");
            assert_eq!(eff, DROPEFFECT_NONE);
            target
                .Drop(Some(&data_obj), MODIFIERKEYS_FLAGS(0), pt, &mut eff)
                .expect("Drop during self-drag");
            assert_eq!(eff, DROPEFFECT_NONE);
        }
        let suppressed = std::mem::take(&mut *state.pending_incoming.lock().expect("lock"));
        assert!(suppressed.is_empty());

        let _ = std::fs::remove_file(&f1);
        let _ = std::fs::remove_file(&f2);
    }

    #[cfg(windows)]
    #[test]
    fn ole_sta_window_discovery_and_pump_succeeds() {
        let handle = std::thread::spawn(|| unsafe {
            use windows::Win32::System::Ole::{OleInitialize, OleUninitialize};
            OleInitialize(None).expect("OleInitialize on dedicated STA thread");
            // Safe when OleMainThreadWndClass has not yet been lazily created
            win_dnd::pump_ole_sta_messages();
            OleUninitialize();
        });
        handle.join().expect("STA test thread completed cleanly");
    }

    #[cfg(windows)]
    #[test]
    fn win32_subclass_blocks_cursor_timer_mouse_during_drag_and_pumps_ole() {
        let handle = std::thread::spawn(|| unsafe {
            use std::sync::atomic::Ordering;
            use windows::Win32::Foundation::{LPARAM, WPARAM};
            use windows::Win32::System::Ole::{OleInitialize, OleUninitialize};
            use windows::Win32::UI::WindowsAndMessaging::{
                CreateWindowExW, DestroyWindow, SendMessageW, WINDOW_EX_STYLE, WM_MOUSEMOVE,
                WM_SETCURSOR, WM_TIMER, WS_OVERLAPPED,
            };
            use windows_core::w;

            OleInitialize(None).expect("OleInitialize");
            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!("dnd_subclass_test"),
                WS_OVERLAPPED,
                0,
                0,
                100,
                100,
                None,
                None,
                None,
                None,
            )
            .expect("CreateWindowExW");

            let bridge = WindowDndBridge::attach(hwnd.0 as isize).expect("attach subclass");
            bridge.ensure_clean_drop_target();
            assert!(bridge.take_last_drag_error().is_none());
            assert!(
                win_dnd::find_thread_ole_window().is_some_and(|h| !h.0.is_null()),
                "OleMainThreadWndClass must exist after RegisterDragDrop"
            );

            // Idle WM_TIMER pumps OleMainThreadWndClass cleanly without hanging
            let timer_idle = SendMessageW(hwnd, WM_TIMER, WPARAM(1), LPARAM(0));
            assert_eq!(timer_idle.0, 0);

            // During active DoDragDrop: WM_SETCURSOR returns TRUE (1) and WM_TIMER / WM_MOUSEMOVE return 0
            bridge.state.drag_in_progress.store(true, Ordering::Release);
            let cur_res = SendMessageW(hwnd, WM_SETCURSOR, WPARAM(hwnd.0 as usize), LPARAM(1));
            assert_eq!(cur_res.0, 1);
            let move_res = SendMessageW(hwnd, WM_MOUSEMOVE, WPARAM(0), LPARAM(0));
            assert_eq!(move_res.0, 0);
            let timer_drag = SendMessageW(hwnd, WM_TIMER, WPARAM(1), LPARAM(0));
            assert_eq!(timer_drag.0, 0);

            bridge.state.drag_in_progress.store(false, Ordering::Release);
            drop(bridge);
            DestroyWindow(hwnd).expect("DestroyWindow");
            OleUninitialize();
        });
        handle.join().expect("Subclass Win32 STA test passed");
    }
}
