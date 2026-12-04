//! # `base_plugin_wgpu_egui` — Adaptador Nativo `wgpu 25` (DX12/Metal/Vulkan) + `egui`
//!
//! Basado en `nih-plug/plugins/examples/byo_gui_wgpu` (`baseview` rev `9a0b42c0` + `wgpu 25` +
//! `egui-wgpu 0.32.3`), con soporte de los 6 `HardwareSkinId`, `GuiContext::request_resize()`,
//! drop entrante de archivos del SO/DAW y guardia obligatoria para superficies `0x0`.

pub mod skins;
pub mod waveform_ruler;

use std::num::{NonZeroIsize, NonZeroU32};
use std::path::PathBuf;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

use base_plugin_core::{
    AtomicMeterBridge, AtomicParamBank, HardwareSkinId, ParamIndex, MAX_PLUGIN_PARAMS,
};
use baseview::{DropEffect, Event, EventStatus, MouseButton, MouseEvent, ScrollDelta, WindowEvent, WindowHandle, WindowOpenOptions, WindowScalePolicy};
use crossbeam::atomic::AtomicCell;
use nih_plug::prelude::{Editor, GuiContext, ParentWindowHandle};
use raw_window_handle::{HasRawDisplayHandle, HasRawWindowHandle, RawWindowHandle};
use serde::{Deserialize, Serialize};

/// Evita configurar swapchains `0x0` cuando un DAW minimiza la ventana del plugin.
#[inline]
pub const fn clamp_surface_extent(width: u32, height: u32) -> (u32, u32) {
    (if width == 0 { 1 } else { width }, if height == 0 { 1 } else { height })
}

#[inline]
pub const fn is_renderable_extent(width: u32, height: u32) -> bool {
    width > 0 && height > 0
}

pub type DawParamSyncCallback = Arc<dyn Fn(&dyn GuiContext, ParamIndex, f32) + Send + Sync>;

pub struct EditorHostBridge<'a> {
    pub gui_context: &'a dyn GuiContext,
    pub param_bank: &'a AtomicParamBank<MAX_PLUGIN_PARAMS>,
    pub meter_bridge: &'a AtomicMeterBridge,
    pub editor_state: &'a WgpuEguiEditorState,
    daw_sync_cb: Option<&'a DawParamSyncCallback>,
    current_skin: &'a mut HardwareSkinId,
    pending_skin: &'a mut Option<HardwareSkinId>,
    pending_file_drag: &'a mut Option<Vec<PathBuf>>,
    last_drag_error: &'a mut Option<String>,
}

impl<'a> EditorHostBridge<'a> {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        gui_context: &'a dyn GuiContext,
        param_bank: &'a AtomicParamBank<MAX_PLUGIN_PARAMS>,
        meter_bridge: &'a AtomicMeterBridge,
        editor_state: &'a WgpuEguiEditorState,
        daw_sync_cb: Option<&'a DawParamSyncCallback>,
        current_skin: &'a mut HardwareSkinId,
        pending_skin: &'a mut Option<HardwareSkinId>,
        pending_file_drag: &'a mut Option<Vec<PathBuf>>,
        last_drag_error: &'a mut Option<String>,
    ) -> Self {
        Self {
            gui_context,
            param_bank,
            meter_bridge,
            editor_state,
            daw_sync_cb,
            current_skin,
            pending_skin,
            pending_file_drag,
            last_drag_error,
        }
    }

    /// Requests a deferred native OS drag-and-drop operation after the current frame presents.
    pub fn start_file_drag(&mut self, paths: Vec<PathBuf>) {
        if !paths.is_empty() {
            *self.pending_file_drag = Some(paths);
        }
    }

    /// Returns and clears any asynchronous native drag error reported by the OS bridge.
    pub fn take_drag_error(&mut self) -> Option<String> {
        self.last_drag_error.take()
    }

    pub fn set_param(&self, param_id: ParamIndex, normalized: f32) {
        let clamped = normalized.clamp(0.0, 1.0);
        self.param_bank.store_normalized(param_id, clamped);
        if let Some(cb) = self.daw_sync_cb {
            cb(self.gui_context, param_id, clamped);
        }
    }

    pub fn skin(&self) -> HardwareSkinId {
        *self.current_skin
    }

    pub fn set_skin(&mut self, skin: HardwareSkinId) {
        *self.current_skin = skin;
        *self.pending_skin = Some(skin);
    }

    pub fn request_resize(&self, width: u32, height: u32) -> bool {
        let (w, h) = clamp_surface_extent(width, height);
        self.editor_state.size.store((w, h));
        self.gui_context.request_resize()
    }
}

pub trait WgpuEguiApp: Send + 'static {
    fn ui(&mut self, ctx: &egui::Context, host: &mut EditorHostBridge<'_>);

    fn on_files_dropped(&mut self, _paths: Vec<PathBuf>) {}
}

#[derive(Debug, Serialize, Deserialize)]
pub struct WgpuEguiEditorState {
    #[serde(with = "nih_plug::params::persist::serialize_atomic_cell")]
    size: AtomicCell<(u32, u32)>,
    #[serde(skip)]
    open: AtomicBool,
}

impl WgpuEguiEditorState {
    pub fn from_size(width: u32, height: u32) -> Arc<Self> {
        Arc::new(Self {
            size: AtomicCell::new(clamp_surface_extent(width, height)),
            open: AtomicBool::new(false),
        })
    }

    pub fn size(&self) -> (u32, u32) {
        self.size.load()
    }

    pub fn is_open(&self) -> bool {
        self.open.load(Ordering::Acquire)
    }
}

pub type AppFactory = Arc<dyn Fn() -> Box<dyn WgpuEguiApp> + Send + Sync>;

pub struct WgpuEguiEditor {
    pub title: String,
    pub editor_state: Arc<WgpuEguiEditorState>,
    pub param_bank: Arc<AtomicParamBank<MAX_PLUGIN_PARAMS>>,
    pub meter_bridge: Arc<AtomicMeterBridge>,
    pub initial_skin: HardwareSkinId,
    pub app_factory: AppFactory,
    pub daw_sync_cb: Option<DawParamSyncCallback>,
    pub scaling_factor: AtomicCell<Option<f32>>,
}

impl WgpuEguiEditor {
    pub fn new<F, A>(
        title: impl Into<String>,
        editor_state: Arc<WgpuEguiEditorState>,
        param_bank: Arc<AtomicParamBank<MAX_PLUGIN_PARAMS>>,
        meter_bridge: Arc<AtomicMeterBridge>,
        initial_skin: HardwareSkinId,
        app_factory: F,
    ) -> Self
    where
        F: Fn() -> A + Send + Sync + 'static,
        A: WgpuEguiApp,
    {
        Self {
            title: title.into(),
            editor_state,
            param_bank,
            meter_bridge,
            initial_skin,
            app_factory: Arc::new(move || Box::new(app_factory())),
            daw_sync_cb: None,
            #[cfg(target_os = "macos")]
            scaling_factor: AtomicCell::new(None),
            #[cfg(not(target_os = "macos"))]
            scaling_factor: AtomicCell::new(Some(1.0)),
        }
    }

    pub fn with_daw_sync(mut self, cb: DawParamSyncCallback) -> Self {
        self.daw_sync_cb = Some(cb);
        self
    }
}

impl Editor for WgpuEguiEditor {
    fn spawn(
        &self,
        parent: ParentWindowHandle,
        context: Arc<dyn GuiContext>,
    ) -> Box<dyn std::any::Any + Send> {
        let (unscaled_width, unscaled_height) = self.editor_state.size();
        let scaling_factor = self.scaling_factor.load();
        let editor_state = Arc::clone(&self.editor_state);
        let param_bank = Arc::clone(&self.param_bank);
        let meter_bridge = Arc::clone(&self.meter_bridge);
        let daw_sync_cb = self.daw_sync_cb.clone();
        let skin = self.initial_skin;
        let app = (self.app_factory)();

        let window = baseview::Window::open_parented(
            &ParentWindowHandleAdapter(parent),
            WindowOpenOptions {
                title: self.title.clone(),
                size: baseview::Size::new(unscaled_width as f64, unscaled_height as f64),
                scale: scaling_factor
                    .map(|f| WindowScalePolicy::ScaleFactor(f as f64))
                    .unwrap_or(WindowScalePolicy::SystemScaleFactor),
                gl_config: None,
            },
            move |window: &mut baseview::Window<'_>| -> WgpuEguiWindow {
                WgpuEguiWindow::new(
                    window,
                    context,
                    editor_state,
                    param_bank,
                    meter_bridge,
                    daw_sync_cb,
                    skin,
                    app,
                    scaling_factor.unwrap_or(1.0),
                )
            },
        );

        self.editor_state.open.store(true, Ordering::Release);
        Box::new(WgpuEguiEditorHandle {
            state: Arc::clone(&self.editor_state),
            window,
        })
    }

    fn size(&self) -> (u32, u32) {
        self.editor_state.size()
    }

    fn set_scale_factor(&self, factor: f32) -> bool {
        if self.editor_state.is_open() {
            return false;
        }
        self.scaling_factor.store(Some(factor));
        true
    }

    fn param_value_changed(&self, _id: &str, _normalized_value: f32) {}
    fn param_modulation_changed(&self, _id: &str, _modulation_offset: f32) {}
    fn param_values_changed(&self) {}
}

struct WgpuEguiEditorHandle {
    state: Arc<WgpuEguiEditorState>,
    window: WindowHandle,
}

unsafe impl Send for WgpuEguiEditorHandle {}

impl Drop for WgpuEguiEditorHandle {
    fn drop(&mut self) {
        self.state.open.store(false, Ordering::Release);
        self.window.close();
    }
}

struct WgpuEguiWindow {
    gui_context: Arc<dyn GuiContext>,
    editor_state: Arc<WgpuEguiEditorState>,
    param_bank: Arc<AtomicParamBank<MAX_PLUGIN_PARAMS>>,
    meter_bridge: Arc<AtomicMeterBridge>,
    daw_sync_cb: Option<DawParamSyncCallback>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    surface: wgpu::Surface<'static>,
    surface_config: wgpu::SurfaceConfiguration,
    renderable: bool,
    egui_ctx: egui::Context,
    egui_renderer: egui_wgpu::Renderer,
    raw_input: egui::RawInput,
    pointer_pos: egui::Pos2,
    modifiers: egui::Modifiers,
    scale_factor: f32,
    started_at: Instant,
    skin: HardwareSkinId,
    app: Box<dyn WgpuEguiApp>,
    dnd_bridge: Option<base_plugin_dnd::WindowDndBridge>,
    last_drag_error: Option<String>,
}

impl WgpuEguiWindow {
    #[allow(clippy::too_many_arguments)]
    fn new(
        window: &mut baseview::Window<'_>,
        gui_context: Arc<dyn GuiContext>,
        editor_state: Arc<WgpuEguiEditorState>,
        param_bank: Arc<AtomicParamBank<MAX_PLUGIN_PARAMS>>,
        meter_bridge: Arc<AtomicMeterBridge>,
        daw_sync_cb: Option<DawParamSyncCallback>,
        skin: HardwareSkinId,
        app: Box<dyn WgpuEguiApp>,
        scale_factor: f32,
    ) -> Self {
        let dnd_bridge = match window.raw_window_handle() {
            RawWindowHandle::Win32(h) => {
                base_plugin_dnd::WindowDndBridge::attach(h.hwnd as isize).ok()
            }
            _ => None,
        };
        let target = baseview_window_to_surface_target(window);
        let (unscaled_w, unscaled_h) = editor_state.size();
        let phys_w = (unscaled_w as f32 * scale_factor).round() as u32;
        let phys_h = (unscaled_h as f32 * scale_factor).round() as u32;
        let renderable = is_renderable_extent(phys_w, phys_h);
        let (width, height) = clamp_surface_extent(phys_w, phys_h);

        let (device, queue, surface, surface_config) =
            pollster::block_on(Self::init_wgpu(target, width, height));

        let egui_ctx = egui::Context::default();
        egui_ctx.set_visuals(skins::visuals_for_skin(skin));
        let egui_renderer =
            egui_wgpu::Renderer::new(&device, surface_config.format, None, 1, false);

        Self {
            gui_context,
            editor_state,
            param_bank,
            meter_bridge,
            daw_sync_cb,
            device,
            queue,
            surface,
            surface_config,
            renderable,
            egui_ctx,
            egui_renderer,
            raw_input: egui::RawInput::default(),
            pointer_pos: egui::Pos2::ZERO,
            modifiers: egui::Modifiers::default(),
            scale_factor: scale_factor.max(0.5),
            started_at: Instant::now(),
            skin,
            app,
            dnd_bridge,
            last_drag_error: None,
        }
    }

    async fn init_wgpu(
        target: wgpu::SurfaceTargetUnsafe,
        width: u32,
        height: u32,
    ) -> (
        wgpu::Device,
        wgpu::Queue,
        wgpu::Surface<'static>,
        wgpu::SurfaceConfiguration,
    ) {
        let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor::default());
        let surface = unsafe { instance.create_surface_unsafe(target) }
            .expect("Failed to create wgpu surface");

        let adapter = match instance
            .request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::HighPerformance,
                force_fallback_adapter: false,
                compatible_surface: Some(&surface),
            })
            .await
        {
            Ok(a) => a,
            Err(_) => instance
                .request_adapter(&wgpu::RequestAdapterOptions {
                    power_preference: wgpu::PowerPreference::LowPower,
                    force_fallback_adapter: false,
                    compatible_surface: Some(&surface),
                })
                .await
                .expect("Failed to find compatible wgpu adapter"),
        };

        let (device, queue) = adapter
            .request_device(&wgpu::DeviceDescriptor {
                label: Some("open_audio_stack_wgpu_device"),
                required_features: wgpu::Features::empty(),
                required_limits: wgpu::Limits::downlevel_webgl2_defaults()
                    .using_resolution(adapter.limits()),
                memory_hints: wgpu::MemoryHints::MemoryUsage,
                ..Default::default()
            })
            .await
            .expect("Failed to create wgpu device");

        let caps = surface.get_capabilities(&adapter);
        let format = caps
            .formats
            .iter()
            .copied()
            .find(|f| !f.is_srgb())
            .unwrap_or(caps.formats[0]);

        let mut config = surface
            .get_default_config(&adapter, width, height)
            .expect("Surface unsupported by adapter");
        config.format = format;
        surface.configure(&device, &config);

        (device, queue, surface, config)
    }
}

impl baseview::WindowHandler for WgpuEguiWindow {
    fn on_frame(&mut self, _window: &mut baseview::Window<'_>) {
        if let Some(dnd) = &self.dnd_bridge {
            dnd.ensure_clean_drop_target();
            for dropped in dnd.drain_incoming_drops() {
                self.app.on_files_dropped(dropped);
            }
            if let Some(err) = dnd.take_last_drag_error() {
                self.last_drag_error = Some(err);
            }
        }

        if !self.renderable
            || !is_renderable_extent(self.surface_config.width, self.surface_config.height)
        {
            return;
        }

        let frame = match self.surface.get_current_texture() {
            Ok(f) => f,
            Err(wgpu::SurfaceError::Lost | wgpu::SurfaceError::Outdated) => {
                self.surface.configure(&self.device, &self.surface_config);
                return;
            }
            Err(_) => return,
        };

        let mut input = std::mem::take(&mut self.raw_input);
        if self
            .dnd_bridge
            .as_ref()
            .is_some_and(|d| d.take_post_drag_egui_reset())
        {
            input.events.push(egui::Event::PointerButton {
                pos: egui::pos2(-10_000.0, -10_000.0),
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            });
            input.events.push(egui::Event::PointerGone);
        }
        input.time = Some(self.started_at.elapsed().as_secs_f64());
        input.modifiers = self.modifiers;
        input.screen_rect = Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(
                self.surface_config.width as f32 / self.scale_factor,
                self.surface_config.height as f32 / self.scale_factor,
            ),
        ));

        let mut pending_skin: Option<HardwareSkinId> = None;
        let mut pending_file_drag: Option<Vec<PathBuf>> = None;
        let full_output = self.egui_ctx.run(input, |ctx| {
            let mut bridge = EditorHostBridge {
                gui_context: self.gui_context.as_ref(),
                param_bank: self.param_bank.as_ref(),
                meter_bridge: self.meter_bridge.as_ref(),
                editor_state: self.editor_state.as_ref(),
                daw_sync_cb: self.daw_sync_cb.as_ref(),
                current_skin: &mut self.skin,
                pending_skin: &mut pending_skin,
                pending_file_drag: &mut pending_file_drag,
                last_drag_error: &mut self.last_drag_error,
            };
            self.app.ui(ctx, &mut bridge);
        });

        if let Some(new_skin) = pending_skin {
            self.egui_ctx.set_visuals(skins::visuals_for_skin(new_skin));
        }

        for (id, delta) in &full_output.textures_delta.set {
            self.egui_renderer
                .update_texture(&self.device, &self.queue, *id, delta);
        }

        let clipped = self
            .egui_ctx
            .tessellate(full_output.shapes, self.scale_factor);
        let screen_desc = egui_wgpu::ScreenDescriptor {
            size_in_pixels: [self.surface_config.width, self.surface_config.height],
            pixels_per_point: self.scale_factor,
        };

        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("egui_encoder"),
            });
        let extra_cmds = self.egui_renderer.update_buffers(
            &self.device,
            &self.queue,
            &mut encoder,
            &clipped,
            &screen_desc,
        );

        let view = frame
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let clear = skins::to_color32(self.skin.palette().bg_primary);
        {
            let mut rpass = encoder
                .begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("egui_render_pass"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &view,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color {
                                r: clear.r() as f64 / 255.0,
                                g: clear.g() as f64 / 255.0,
                                b: clear.b() as f64 / 255.0,
                                a: 1.0,
                            }),
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                })
                .forget_lifetime();

            self.egui_renderer
                .render(&mut rpass, &clipped, &screen_desc);
        }

        let mut submit_bufs = extra_cmds;
        submit_bufs.push(encoder.finish());
        self.queue.submit(submit_bufs);
        frame.present();

        for id in &full_output.textures_delta.free {
            self.egui_renderer.free_texture(id);
        }

        if let Some(paths) = pending_file_drag {
            if let Some(dnd) = &self.dnd_bridge {
                if let Err(err) = dnd.schedule_outgoing_drag(paths) {
                    self.last_drag_error = Some(err);
                }
            }
        }
    }

    fn on_event(&mut self, _window: &mut baseview::Window<'_>, event: Event) -> EventStatus {
        match event {
            Event::Window(WindowEvent::Resized(info)) => {
                let logical = info.logical_size();
                let phys = info.physical_size();
                self.renderable = is_renderable_extent(phys.width, phys.height);
                if self.renderable {
                    self.scale_factor = info.scale() as f32;
                    self.editor_state
                        .size
                        .store((logical.width.round() as u32, logical.height.round() as u32));
                    self.surface_config.width = phys.width;
                    self.surface_config.height = phys.height;
                    self.surface.configure(&self.device, &self.surface_config);
                }
                EventStatus::Captured
            }
            Event::Mouse(me) => match me {
                MouseEvent::CursorMoved { position, modifiers } => {
                    self.modifiers = to_egui_modifiers(modifiers);
                    self.pointer_pos = egui::pos2(position.x as f32, position.y as f32);
                    self.raw_input
                        .events
                        .push(egui::Event::PointerMoved(self.pointer_pos));
                    EventStatus::Captured
                }
                MouseEvent::ButtonPressed { button, modifiers } => {
                    self.modifiers = to_egui_modifiers(modifiers);
                    if let Some(btn) = to_egui_button(button) {
                        self.raw_input.events.push(egui::Event::PointerButton {
                            pos: self.pointer_pos,
                            button: btn,
                            pressed: true,
                            modifiers: self.modifiers,
                        });
                    }
                    EventStatus::Captured
                }
                MouseEvent::ButtonReleased { button, modifiers } => {
                    self.modifiers = to_egui_modifiers(modifiers);
                    if button == MouseButton::Left
                        && self
                            .dnd_bridge
                            .as_ref()
                            .is_some_and(|d| d.take_suppress_lbutton_up())
                    {
                        return EventStatus::Captured;
                    }
                    if let Some(btn) = to_egui_button(button) {
                        self.raw_input.events.push(egui::Event::PointerButton {
                            pos: self.pointer_pos,
                            button: btn,
                            pressed: false,
                            modifiers: self.modifiers,
                        });
                    }
                    EventStatus::Captured
                }
                MouseEvent::WheelScrolled { delta, modifiers } => {
                    self.modifiers = to_egui_modifiers(modifiers);
                    let (unit, d) = match delta {
                        ScrollDelta::Lines { x, y } => (egui::MouseWheelUnit::Line, egui::vec2(x, y)),
                        ScrollDelta::Pixels { x, y } => {
                            (egui::MouseWheelUnit::Point, egui::vec2(x, y))
                        }
                    };
                    self.raw_input.events.push(egui::Event::MouseWheel {
                        unit,
                        delta: d,
                        modifiers: self.modifiers,
                    });
                    EventStatus::Captured
                }
                MouseEvent::CursorLeft => {
                    self.raw_input.events.push(egui::Event::PointerGone);
                    EventStatus::Captured
                }
                MouseEvent::DragEntered { .. } | MouseEvent::DragMoved { .. } => {
                    if self
                        .dnd_bridge
                        .as_ref()
                        .is_some_and(|d| d.is_dragging_out())
                    {
                        EventStatus::Ignored
                    } else {
                        EventStatus::AcceptDrop(DropEffect::Copy)
                    }
                }
                MouseEvent::DragDropped { data, .. } => {
                    if self
                        .dnd_bridge
                        .as_ref()
                        .is_some_and(|d| d.is_dragging_out())
                    {
                        return EventStatus::Ignored;
                    }
                    if self.dnd_bridge.is_none() {
                        if let baseview::DropData::Files(paths) = data {
                            self.app.on_files_dropped(paths);
                        }
                    }
                    EventStatus::AcceptDrop(DropEffect::Copy)
                }
                _ => EventStatus::Ignored,
            },
            Event::Keyboard(ke) => {
                self.modifiers = to_egui_modifiers(ke.modifiers);
                if ke.state == keyboard_types::KeyState::Down {
                    if let keyboard_types::Key::Character(ref ch) = ke.key {
                        if !self.modifiers.ctrl && !self.modifiers.command {
                            self.raw_input.events.push(egui::Event::Text(ch.clone()));
                        }
                    }
                }
                if let Some(key) = to_egui_key(&ke.key) {
                    self.raw_input.events.push(egui::Event::Key {
                        key,
                        physical_key: None,
                        pressed: ke.state == keyboard_types::KeyState::Down,
                        repeat: ke.repeat,
                        modifiers: self.modifiers,
                    });
                    EventStatus::Captured
                } else {
                    EventStatus::Ignored
                }
            }
            _ => EventStatus::Ignored,
        }
    }
}

fn to_egui_modifiers(m: keyboard_types::Modifiers) -> egui::Modifiers {
    use keyboard_types::Modifiers;
    let ctrl = m.contains(Modifiers::CONTROL);
    let meta = m.contains(Modifiers::META);
    egui::Modifiers {
        alt: m.contains(Modifiers::ALT),
        ctrl,
        shift: m.contains(Modifiers::SHIFT),
        mac_cmd: meta,
        command: ctrl || meta,
    }
}

fn to_egui_button(b: MouseButton) -> Option<egui::PointerButton> {
    match b {
        MouseButton::Left => Some(egui::PointerButton::Primary),
        MouseButton::Right => Some(egui::PointerButton::Secondary),
        MouseButton::Middle => Some(egui::PointerButton::Middle),
        MouseButton::Back => Some(egui::PointerButton::Extra1),
        MouseButton::Forward => Some(egui::PointerButton::Extra2),
        MouseButton::Other(_) => None,
    }
}

fn to_egui_key(k: &keyboard_types::Key) -> Option<egui::Key> {
    use keyboard_types::Key;
    match k {
        Key::ArrowDown => Some(egui::Key::ArrowDown),
        Key::ArrowLeft => Some(egui::Key::ArrowLeft),
        Key::ArrowRight => Some(egui::Key::ArrowRight),
        Key::ArrowUp => Some(egui::Key::ArrowUp),
        Key::Escape => Some(egui::Key::Escape),
        Key::Tab => Some(egui::Key::Tab),
        Key::Backspace => Some(egui::Key::Backspace),
        Key::Enter => Some(egui::Key::Enter),
        Key::Delete => Some(egui::Key::Delete),
        Key::Home => Some(egui::Key::Home),
        Key::End => Some(egui::Key::End),
        Key::Character(s) => match s.to_ascii_lowercase().as_str() {
            " " => Some(egui::Key::Space),
            "0" => Some(egui::Key::Num0),
            "1" => Some(egui::Key::Num1),
            "2" => Some(egui::Key::Num2),
            "3" => Some(egui::Key::Num3),
            "4" => Some(egui::Key::Num4),
            "5" => Some(egui::Key::Num5),
            "6" => Some(egui::Key::Num6),
            "7" => Some(egui::Key::Num7),
            "8" => Some(egui::Key::Num8),
            "9" => Some(egui::Key::Num9),
            "a" => Some(egui::Key::A),
            "b" => Some(egui::Key::B),
            "c" => Some(egui::Key::C),
            "d" => Some(egui::Key::D),
            "e" => Some(egui::Key::E),
            "f" => Some(egui::Key::F),
            "g" => Some(egui::Key::G),
            "h" => Some(egui::Key::H),
            "i" => Some(egui::Key::I),
            "j" => Some(egui::Key::J),
            "k" => Some(egui::Key::K),
            "l" => Some(egui::Key::L),
            "m" => Some(egui::Key::M),
            "n" => Some(egui::Key::N),
            "o" => Some(egui::Key::O),
            "p" => Some(egui::Key::P),
            "q" => Some(egui::Key::Q),
            "r" => Some(egui::Key::R),
            "s" => Some(egui::Key::S),
            "t" => Some(egui::Key::T),
            "u" => Some(egui::Key::U),
            "v" => Some(egui::Key::V),
            "w" => Some(egui::Key::W),
            "x" => Some(egui::Key::X),
            "y" => Some(egui::Key::Y),
            "z" => Some(egui::Key::Z),
            "," => Some(egui::Key::Comma),
            "." => Some(egui::Key::Period),
            "-" => Some(egui::Key::Minus),
            "=" => Some(egui::Key::Equals),
            "[" => Some(egui::Key::OpenBracket),
            "]" => Some(egui::Key::CloseBracket),
            ";" => Some(egui::Key::Semicolon),
            "'" => Some(egui::Key::Quote),
            _ => None,
        },
        _ => None,
    }
}

struct ParentWindowHandleAdapter(ParentWindowHandle);

unsafe impl HasRawWindowHandle for ParentWindowHandleAdapter {
    fn raw_window_handle(&self) -> RawWindowHandle {
        match self.0 {
            ParentWindowHandle::X11Window(window) => {
                let mut handle = raw_window_handle::XcbWindowHandle::empty();
                handle.window = window;
                RawWindowHandle::Xcb(handle)
            }
            ParentWindowHandle::AppKitNsView(ns_view) => {
                let mut handle = raw_window_handle::AppKitWindowHandle::empty();
                handle.ns_view = ns_view;
                RawWindowHandle::AppKit(handle)
            }
            ParentWindowHandle::Win32Hwnd(hwnd) => {
                let mut handle = raw_window_handle::Win32WindowHandle::empty();
                handle.hwnd = hwnd;
                RawWindowHandle::Win32(handle)
            }
        }
    }
}

fn baseview_window_to_surface_target(window: &baseview::Window<'_>) -> wgpu::SurfaceTargetUnsafe {
    let raw_display_handle = window.raw_display_handle();
    let raw_window_handle = window.raw_window_handle();

    wgpu::SurfaceTargetUnsafe::RawHandle {
        raw_display_handle: match raw_display_handle {
            raw_window_handle::RawDisplayHandle::AppKit(_) => {
                raw_window_handle_06::RawDisplayHandle::AppKit(
                    raw_window_handle_06::AppKitDisplayHandle::new(),
                )
            }
            raw_window_handle::RawDisplayHandle::Xlib(handle) => {
                raw_window_handle_06::RawDisplayHandle::Xlib(
                    raw_window_handle_06::XlibDisplayHandle::new(
                        NonNull::new(handle.display),
                        handle.screen,
                    ),
                )
            }
            raw_window_handle::RawDisplayHandle::Xcb(handle) => {
                raw_window_handle_06::RawDisplayHandle::Xcb(
                    raw_window_handle_06::XcbDisplayHandle::new(
                        NonNull::new(handle.connection),
                        handle.screen,
                    ),
                )
            }
            raw_window_handle::RawDisplayHandle::Windows(_) => {
                raw_window_handle_06::RawDisplayHandle::Windows(
                    raw_window_handle_06::WindowsDisplayHandle::new(),
                )
            }
            _ => unreachable!("Unsupported display handle"),
        },
        raw_window_handle: match raw_window_handle {
            raw_window_handle::RawWindowHandle::AppKit(handle) => {
                raw_window_handle_06::RawWindowHandle::AppKit(
                    raw_window_handle_06::AppKitWindowHandle::new(
                        NonNull::new(handle.ns_view).expect("null ns_view"),
                    ),
                )
            }
            raw_window_handle::RawWindowHandle::Xlib(handle) => {
                raw_window_handle_06::RawWindowHandle::Xlib(
                    raw_window_handle_06::XlibWindowHandle::new(handle.window),
                )
            }
            raw_window_handle::RawWindowHandle::Xcb(handle) => {
                raw_window_handle_06::RawWindowHandle::Xcb(
                    raw_window_handle_06::XcbWindowHandle::new(
                        NonZeroU32::new(handle.window).expect("zero xcb window"),
                    ),
                )
            }
            raw_window_handle::RawWindowHandle::Win32(handle) => {
                let mut raw_handle = raw_window_handle_06::Win32WindowHandle::new(
                    NonZeroIsize::new(handle.hwnd as isize).expect("zero hwnd"),
                );
                raw_handle.hinstance = NonZeroIsize::new(handle.hinstance as isize);
                raw_window_handle_06::RawWindowHandle::Win32(raw_handle)
            }
            _ => unreachable!("Unsupported window handle"),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamp_surface_extent_never_returns_zero_on_minimized_window() {
        assert_eq!(clamp_surface_extent(0, 0), (1, 1));
        assert_eq!(clamp_surface_extent(880, 0), (880, 1));
        assert!(!is_renderable_extent(0, 580));
        assert!(is_renderable_extent(880, 580));
    }

    #[test]
    fn builds_distinct_egui_visuals_for_all_six_skins() {
        for skin in HardwareSkinId::ALL {
            let visuals = skins::visuals_for_skin(skin);
            assert_eq!(visuals.panel_fill, skins::to_color32(skin.palette().bg_panel));
            assert_eq!(visuals.dark_mode, !skin.palette().is_light);
        }
    }

    #[test]
    fn waveform_ruler_snaps_shifts_and_clamps_zoom() {
        let beats = vec![0.0, 0.5, 1.0, 1.5, 2.0];
        let downbeats = vec![0.0, 2.0];
        assert!((waveform_ruler::snap_time_to_grid(0.94, &beats, &downbeats, true) - 1.0).abs() < 1e-5);
        assert!((waveform_ruler::snap_time_to_grid(0.94, &beats, &downbeats, false) - 0.94).abs() < 1e-5);

        let (a, b) = waveform_ruler::shift_loop_window(1.0, 2.0, 1.5, 3.0);
        assert!((a - 2.0).abs() < 1e-5 && (b - 3.0).abs() < 1e-5);

        assert!((waveform_ruler::clamp_zoom(0.2) - 1.0).abs() < 1e-5);
        assert!((waveform_ruler::clamp_zoom(64.0) - 32.0).abs() < 1e-5);
    }

    #[test]
    fn test_to_egui_key_maps_qwerty_letters_digits_and_piano_punctuation() {
        use keyboard_types::Key;
        assert_eq!(to_egui_key(&Key::Character("q".into())), Some(egui::Key::Q));
        assert_eq!(to_egui_key(&Key::Character("Q".into())), Some(egui::Key::Q));
        assert_eq!(
            to_egui_key(&Key::Character("0".into())),
            Some(egui::Key::Num0)
        );
        assert_eq!(
            to_egui_key(&Key::Character(",".into())),
            Some(egui::Key::Comma)
        );
        assert_eq!(
            to_egui_key(&Key::Character(".".into())),
            Some(egui::Key::Period)
        );
    }
}
