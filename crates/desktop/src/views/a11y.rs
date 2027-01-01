use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use gpui::{
    Action as _, AnyElement, App, Bounds, BoxShadow, ClickEvent, Div, Element, ElementId,
    FocusHandle, Global, GlobalElementId, Hsla, InspectorElementId, InteractiveElement as _,
    IntoElement, KeyBinding, KeyDownEvent, LayoutId, ParentElement as _, Pixels, Role,
    ScrollHandle, SharedString, Stateful, StatefulInteractiveElement as _, Styled as _, Unbind,
    WeakFocusHandle, Window, accesskit::Toggled, div, prelude::FluentBuilder as _, px,
};
use gpui_component::input::{IndentInline, OutdentInline, Textarea};
use gpui_component::live_region::LiveRegion;

use crate::theme::CadetPalette;

pub const CADET_CONTROL_CONTEXT: &str = "CadetControl";
const TAB_TEXTAREA_CONTEXT: &str = "CadetTabTextarea";

struct TabTextareaKeymapInitialized;
impl Global for TabTextareaKeymapInitialized {}

pub fn init_tab_textarea_keybindings(cx: &mut App) {
    if cx.has_global::<TabTextareaKeymapInitialized>() {
        return;
    }
    cx.set_global(TabTextareaKeymapInitialized);
    cx.bind_keys([
        KeyBinding::new(
            "tab",
            Unbind(IndentInline.name().into()),
            Some("CadetTabTextarea > Input"),
        ),
        KeyBinding::new(
            "shift-tab",
            Unbind(OutdentInline.name().into()),
            Some("CadetTabTextarea > Input"),
        ),
    ]);
}

pub fn is_cadet_control_context(window: &Window) -> bool {
    let stack = window.context_stack();
    let in_control = stack.iter().any(|ctx| ctx.contains(CADET_CONTROL_CONTEXT));
    let in_text_input = stack
        .iter()
        .any(|ctx| ctx.contains("Input") || ctx.contains("Editor"));
    in_control && !in_text_input
}

pub fn claim_enter(event: &KeyDownEvent, window: &mut Window, _: &mut App) {
    if event.keystroke.key == "enter" && !event.keystroke.modifiers.modified() {
        window.prevent_default();
    }
}

pub fn focus_ring(color: Hsla) -> Vec<BoxShadow> {
    vec![
        BoxShadow::new(px(0.), px(0.), color)
            .spread_radius(px(2.))
            .inset(),
    ]
}

pub fn primary_focus_ring(palette: &CadetPalette) -> Vec<BoxShadow> {
    focus_ring(palette.accent_foreground)
}

pub fn control_scope(child: impl IntoElement) -> Div {
    div().key_context(CADET_CONTROL_CONTEXT).child(child)
}

pub fn activates_task_row(event: &ClickEvent) -> bool {
    !matches!(event, ClickEvent::Mouse(mouse) if mouse.down.click_count < 2)
}

pub fn interactive_control(
    el: Stateful<Div>,
    role: Role,
    label: impl Into<SharedString>,
    enabled: bool,
    ring: Vec<BoxShadow>,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    let el = el.role(role).aria_label(label);
    if enabled {
        el.key_context(CADET_CONTROL_CONTEXT)
            .focusable()
            .tab_stop(true)
            .focus_visible(move |s| s.shadow(ring.clone()))
            .cursor_pointer()
            .on_any_mouse_down(|_, window, _| {
                window.prevent_default();
            })
            .on_key_down(claim_enter)
            .on_click(on_click)
    } else {
        el.a11y_synthetic_children(|builder| builder.parent_node().set_disabled())
    }
}

pub fn interactive_control_with_focus(
    el: Stateful<Div>,
    focus: &FocusHandle,
    role: Role,
    label: impl Into<SharedString>,
    enabled: bool,
    ring: Vec<BoxShadow>,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    let el = el.role(role).aria_label(label);
    if enabled {
        el.key_context(CADET_CONTROL_CONTEXT)
            .track_focus(&focus.clone().tab_index(0).tab_stop(true))
            .focus_visible(move |s| s.shadow(ring.clone()))
            .cursor_pointer()
            .on_any_mouse_down(|_, window, _| {
                window.prevent_default();
            })
            .on_key_down(claim_enter)
            .on_click(on_click)
    } else {
        el.a11y_synthetic_children(|builder| builder.parent_node().set_disabled())
    }
}

pub fn accessible_button(
    el: Stateful<Div>,
    label: impl Into<SharedString>,
    enabled: bool,
    palette: &CadetPalette,
    on_click: impl Fn(&mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    interactive_control(
        el,
        Role::Button,
        label,
        enabled,
        focus_ring(palette.accent),
        move |_, window, cx| on_click(window, cx),
    )
}

pub fn accessible_button_with_focus(
    el: Stateful<Div>,
    focus: &FocusHandle,
    label: impl Into<SharedString>,
    enabled: bool,
    palette: &CadetPalette,
    on_click: impl Fn(&mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    interactive_control_with_focus(
        el,
        focus,
        Role::Button,
        label,
        enabled,
        focus_ring(palette.accent),
        move |_, window, cx| on_click(window, cx),
    )
}

pub fn accessible_primary_button(
    el: Stateful<Div>,
    label: impl Into<SharedString>,
    enabled: bool,
    palette: &CadetPalette,
    on_click: impl Fn(&mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    interactive_control(
        el,
        Role::Button,
        label,
        enabled,
        primary_focus_ring(palette),
        move |_, window, cx| on_click(window, cx),
    )
}

pub fn accessible_toggle(
    el: Stateful<Div>,
    label: impl Into<SharedString>,
    toggled: bool,
    enabled: bool,
    palette: &CadetPalette,
    on_click: impl Fn(&mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    accessible_button(el, label, enabled, palette, on_click).aria_toggled(if toggled {
        Toggled::True
    } else {
        Toggled::False
    })
}

pub fn accessible_checkbox(
    el: Stateful<Div>,
    label: impl Into<SharedString>,
    checked: bool,
    enabled: bool,
    palette: &CadetPalette,
    on_click: impl Fn(&mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    interactive_control(
        el,
        Role::CheckBox,
        label,
        enabled,
        focus_ring(palette.accent),
        move |_, window, cx| on_click(window, cx),
    )
    .aria_toggled(if checked {
        Toggled::True
    } else {
        Toggled::False
    })
}

pub fn accessible_disclosure(
    el: Stateful<Div>,
    label: impl Into<SharedString>,
    expanded: bool,
    enabled: bool,
    palette: &CadetPalette,
    on_click: impl Fn(&mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    accessible_button(el, label, enabled, palette, on_click).aria_expanded(expanded)
}

pub fn accessible_disclosure_with_focus(
    el: Stateful<Div>,
    focus: &FocusHandle,
    label: impl Into<SharedString>,
    expanded: bool,
    enabled: bool,
    palette: &CadetPalette,
    on_click: impl Fn(&mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    accessible_button_with_focus(el, focus, label, enabled, palette, on_click)
        .aria_expanded(expanded)
}

pub fn wrap_tab_traversable_textarea(
    id: impl Into<ElementId>,
    textarea: Textarea,
) -> Stateful<Div> {
    div()
        .id(id)
        .key_context(TAB_TEXTAREA_CONTEXT)
        .w_full()
        .child(textarea)
}

pub fn tab_traversable_textarea(
    id: impl Into<ElementId>,
    textarea: Textarea,
    cx: &mut App,
) -> Stateful<Div> {
    init_tab_textarea_keybindings(cx);
    wrap_tab_traversable_textarea(id, textarea)
}

pub fn live_status(id: impl Into<ElementId>, text: impl Into<SharedString>) -> LiveRegion {
    LiveRegion::new(id, text)
}

pub fn live_alert(id: impl Into<ElementId>, text: impl Into<SharedString>) -> LiveRegion {
    LiveRegion::new(id, text).assertive()
}

pub fn accessible_heading(
    id: impl Into<ElementId>,
    level: usize,
    text: impl Into<SharedString>,
) -> Stateful<Div> {
    let text = text.into();
    div()
        .id(id)
        .role(Role::Heading)
        .aria_level(level)
        .aria_label(text.clone())
        .child(text)
}

pub fn accessible_label_node(
    id: impl Into<ElementId>,
    text: impl Into<SharedString>,
) -> Stateful<Div> {
    let text = text.into();
    div()
        .id(id)
        .role(Role::Label)
        .aria_value(text.clone())
        .child(text)
}

pub fn maybe_selected(el: Stateful<Div>, selected: bool) -> Stateful<Div> {
    el.when(selected, |this| this.aria_selected(true))
}

#[derive(Default, PartialEq)]
pub struct RevealedFocusState {
    handle: Option<WeakFocusHandle>,
    stacked: Option<bool>,
    viewport_h: i32,
}

#[derive(Clone, Default)]
pub struct FocusHandlePool {
    handles: Rc<RefCell<HashMap<SharedString, FocusHandle>>>,
}

impl FocusHandlePool {
    pub fn get_or_insert(&self, key: &SharedString, cx: &mut App) -> FocusHandle {
        self.handles
            .borrow_mut()
            .entry(key.clone())
            .or_insert_with(|| cx.focus_handle())
            .clone()
    }
}

#[derive(Clone)]
pub struct FocusRevealCtx {
    pub scroll: Option<ScrollHandle>,
    pub handles: FocusHandlePool,
    pub last: Rc<RefCell<RevealedFocusState>>,
    pub stacked: bool,
}

impl FocusRevealCtx {
    pub fn wrap(&self, focus: FocusHandle, child: impl IntoElement) -> AnyElement {
        RevealOnFocus {
            child: child.into_any_element(),
            focus,
            ctx: self.clone(),
        }
        .into_any_element()
    }

    pub fn control(
        &self,
        key: impl Into<SharedString>,
        build: impl FnOnce(&FocusHandle) -> AnyElement + 'static,
    ) -> AnyElement {
        RevealControl {
            key: key.into(),
            ctx: self.clone(),
            build: Some(Box::new(build)),
        }
        .into_any_element()
    }

    pub fn clear_stale(&self) -> AnyElement {
        ClearStaleFocus {
            last: Rc::clone(&self.last),
        }
        .into_any_element()
    }

    pub fn reveal_if_changed(
        &self,
        focus: &FocusHandle,
        bounds: Bounds<Pixels>,
        window: &mut Window,
        cx: &mut App,
    ) {
        let Some(scroll) = self.scroll.as_ref() else {
            return;
        };
        let viewport = scroll.bounds();
        if viewport.size.height <= px(0.) {
            return;
        }
        let current = RevealedFocusState {
            handle: Some(focus.downgrade()),
            stacked: Some(self.stacked),
            viewport_h: f32::from(viewport.size.height).round() as i32,
        };
        if *self.last.borrow() == current {
            return;
        }
        *self.last.borrow_mut() = current;
        let margin = if bounds.size.height >= viewport.size.height {
            px(0.)
        } else {
            ((viewport.size.height - bounds.size.height) / 2.).clamp(px(0.), px(12.))
        };
        let dy = if bounds.size.height > viewport.size.height {
            viewport.top() - bounds.top()
        } else if bounds.bottom() > viewport.bottom() {
            viewport.bottom() - bounds.bottom() - margin
        } else if bounds.top() < viewport.top() {
            viewport.top() - bounds.top() + margin
        } else {
            return;
        };
        let mut offset = scroll.offset();
        let max_y = scroll.max_offset().y.max(px(0.));
        let next_y = (offset.y + dy).clamp(-max_y, px(0.));
        if next_y == offset.y {
            return;
        }
        offset.y = next_y;
        scroll.set_offset(offset);
        window.defer(cx, |window, _| {
            window.refresh();
        });
    }
}

struct RevealOnFocus {
    child: AnyElement,
    focus: FocusHandle,
    ctx: FocusRevealCtx,
}

impl Element for RevealOnFocus {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        (self.child.request_layout(window, cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _state: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) {
        self.child.prepaint(window, cx);
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _state: &mut Self::RequestLayoutState,
        _prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        self.child.paint(window, cx);
        if self.focus.contains_focused(window, cx) {
            self.ctx.reveal_if_changed(&self.focus, bounds, window, cx);
        }
    }
}

type BuildWithFocus = Box<dyn FnOnce(&FocusHandle) -> AnyElement>;

struct RevealControl {
    key: SharedString,
    ctx: FocusRevealCtx,
    build: Option<BuildWithFocus>,
}

impl Element for RevealControl {
    type RequestLayoutState = (FocusHandle, AnyElement);
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let handle = self.ctx.handles.get_or_insert(&self.key, cx);
        let mut child = (self.build.take().expect("RevealControl built once"))(&handle);
        let layout_id = child.request_layout(window, cx);
        (layout_id, (handle, child))
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        state: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) {
        state.1.prepaint(window, cx);
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        state: &mut Self::RequestLayoutState,
        _prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        state.1.paint(window, cx);
        if state.0.contains_focused(window, cx) {
            self.ctx.reveal_if_changed(&state.0, bounds, window, cx);
        }
    }
}

struct ClearStaleFocus {
    last: Rc<RefCell<RevealedFocusState>>,
}

impl Element for ClearStaleFocus {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        (window.request_layout(Default::default(), [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _state: &mut Self::RequestLayoutState,
        _window: &mut Window,
        _cx: &mut App,
    ) {
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _state: &mut Self::RequestLayoutState,
        _prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let stale = self.last.borrow().handle.as_ref().is_some_and(|weak| {
            !weak
                .upgrade()
                .is_some_and(|handle| handle.contains_focused(window, cx))
        });
        if stale {
            *self.last.borrow_mut() = RevealedFocusState::default();
        }
    }
}
