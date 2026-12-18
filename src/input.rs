//! Input handling. Backends translate their events into the `on_*` methods, which is also where
//! tests inject input.

use std::time::{Duration, Instant};

use smithay::{
    backend::input::{
        AbsolutePositionEvent, Axis, AxisSource, ButtonState, Event, InputBackend, InputEvent,
        InputTime, KeyState, KeyboardKeyEvent, Keycode, PointerAxisEvent, PointerButtonEvent,
        PointerMotionEvent,
    },
    input::{
        keyboard::{FilterResult, Keysym, KeysymHandle, ModifiersState},
        pointer::{AxisFrame, ButtonEvent, RelativeMotionEvent},
    },
    reexports::{
        calloop::timer::{TimeoutAction, Timer},
        wayland_server::protocol::wl_surface::WlSurface,
    },
    utils::{Logical, Point, SERIAL_COUNTER, Serial},
    wayland::{
        compositor::RegionAttributes,
        pointer_constraints::{PointerConstraint, with_pointer_constraint},
    },
};

use crate::{
    Wirbel,
    config::{Action, BTN_LEFT},
    input_filter::{KeyVerdict, Verdict},
    layout::Direction,
    state::Target,
};

/// xkb codes are evdev codes shifted by this.
const XKB_OFFSET: u32 = 8;
const SWITCH_VT_1: u32 = Keysym::XF86_Switch_VT_1.raw();
const SWITCH_VT_12: u32 = Keysym::XF86_Switch_VT_12.raw();
const F1: u32 = Keysym::F1.raw();
const F12: u32 = Keysym::F12.raw();

/// Whether this is a key that only changes what other keys do.
fn is_modifier_key(handle: &KeysymHandle<'_>) -> bool {
    handle.raw_syms().iter().any(|sym| {
        matches!(
            *sym,
            Keysym::Shift_L
                | Keysym::Shift_R
                | Keysym::Control_L
                | Keysym::Control_R
                | Keysym::Alt_L
                | Keysym::Alt_R
                | Keysym::Meta_L
                | Keysym::Meta_R
                | Keysym::Super_L
                | Keysym::Super_R
                | Keysym::ISO_Level3_Shift
        )
    })
}

/// The VT a key asks for: `XF86Switch_VT_n`, or Ctrl+Alt+Fn for keymaps without those symbols.
fn vt_of_key(modifiers: &ModifiersState, handle: &KeysymHandle<'_>) -> Option<i32> {
    let number = |sym: u32, first: u32| (sym - first + 1) as i32;
    let modified = handle.modified_sym().raw();
    if (SWITCH_VT_1..=SWITCH_VT_12).contains(&modified) {
        return Some(number(modified, SWITCH_VT_1));
    }
    let function = handle
        .raw_syms()
        .iter()
        .map(|sym| sym.raw())
        .find(|sym| (F1..=F12).contains(sym))?;
    (modifiers.ctrl && modifiers.alt).then(|| number(function, F1))
}

impl Wirbel {
    pub fn process_input_event<I: InputBackend>(&mut self, event: InputEvent<I>) {
        match event {
            InputEvent::Keyboard { event } => {
                self.on_key(event.key_code(), event.state(), event.time());
            }
            InputEvent::PointerMotion { event } => {
                self.on_pointer_delta(event.delta(), event.delta_unaccel(), event.time());
            }
            InputEvent::PointerMotionAbsolute { event } => {
                // Absolute devices only exist in the nested backend, which has one output.
                let Some(geometry) = self
                    .monitors
                    .first()
                    .and_then(|monitor| self.space.output_geometry(&monitor.output))
                else {
                    return;
                };
                let position = event.position_transformed(geometry.size) + geometry.loc.to_f64();
                self.on_pointer_absolute(position, event.time());
            }
            InputEvent::PointerButton { event } => {
                self.on_pointer_button(event.button_code(), event.state(), event.time());
            }
            InputEvent::PointerAxis { event } => {
                let mut scroll = Scroll::new(event.source(), event.time());
                for axis in [Axis::Horizontal, Axis::Vertical] {
                    scroll.set(axis, event.amount(axis), event.amount_v120(axis));
                }
                self.on_pointer_axis(scroll);
            }
            _ => {}
        }
    }

    /// The user did something, so the session is not idle.
    fn note_activity(&mut self) {
        let seat = self.seat.clone();
        self.idle_notifier_state.notify_activity(&seat);
    }

    /// An input filter sees the key before binds and clients (see `crate::input_filter`). Binds
    /// take the key from clients, press and release alike. A bind on a modifier key leaves
    /// it to clients: wl_keyboard only sends modifiers along with a key that reaches them, so they
    /// would miss that Shift is down. A locked session has no binds: every key belongs to the lock
    /// screen. The two ways out work regardless, the session stays locked behind them: the
    /// emergency chord and switching the VT.
    pub fn on_key(&mut self, key: Keycode, state: KeyState, time: InputTime) {
        // The user's own input takes the keyboard and the pointer back from a parked window
        // first (see `crate::vwm::park`); keys typed into that window do not come this way.
        self.vwm_end_borrow();
        let evdev = key.raw().saturating_sub(XKB_OFFSET) as u16;
        if self.chord.feed(evdev, state == KeyState::Pressed) {
            (self.emergency)();
        }
        self.note_activity();
        self.stop_bind_repeat();
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };
        let serial = SERIAL_COUNTER.next_serial();
        if state == KeyState::Pressed {
            self.last_press = serial;
        }
        let action = keyboard.input(
            self,
            key,
            state,
            serial,
            time,
            |wirbel, modifiers, handle| match state {
                KeyState::Pressed
                    if let Some(vt) = vt_of_key(modifiers, &handle)
                        && wirbel.change_vt.is_some() =>
                {
                    wirbel.swallowed_keys.push(key);
                    FilterResult::Intercept(Some(Action::ChangeVt(vt)))
                }
                KeyState::Pressed if wirbel.lock.is_active() => FilterResult::Forward,
                KeyState::Pressed
                    if let Some(action) = wirbel.filter_key(modifiers, &handle, true) =>
                {
                    // Modifier keys go on regardless, as for binds: a client that gets the
                    // keyboard later must see them go up.
                    if is_modifier_key(&handle) {
                        wirbel.modifier_action = action;
                        FilterResult::Forward
                    } else {
                        wirbel.swallowed_keys.push(key);
                        FilterResult::Intercept(action)
                    }
                }
                KeyState::Pressed
                    if wirbel.plugin_input.in_session()
                        && handle.modified_sym() == Keysym::Escape =>
                {
                    wirbel.end_session(false);
                    wirbel.swallowed_keys.push(key);
                    FilterResult::Intercept(None)
                }
                KeyState::Pressed
                    if !is_modifier_key(&handle)
                        && wirbel.focused.as_ref().is_some_and(|window| {
                            let app_id = crate::handlers::window_names(window).1;
                            wirbel.config.passes_key(&app_id, modifiers.into(), &handle)
                        }) =>
                {
                    FilterResult::Forward
                }
                KeyState::Pressed => {
                    let action = wirbel.config.action_for_key(modifiers.into(), &handle);
                    match action.cloned() {
                        Some(action) if is_modifier_key(&handle) => {
                            wirbel.modifier_action = Some(action);
                            FilterResult::Forward
                        }
                        Some(action) => {
                            wirbel.swallowed_keys.push(key);
                            FilterResult::Intercept(Some(action))
                        }
                        None => FilterResult::Forward,
                    }
                }
                KeyState::Released => {
                    let filtered = wirbel.filter_key(modifiers, &handle, false).is_some();
                    let swallowed = wirbel.swallowed_keys.iter().position(|other| *other == key);
                    match swallowed {
                        Some(index) => {
                            wirbel.swallowed_keys.swap_remove(index);
                            FilterResult::Intercept(None)
                        }
                        None if filtered && !is_modifier_key(&handle) => {
                            FilterResult::Intercept(None)
                        }
                        None => FilterResult::Forward,
                    }
                }
            },
        );
        if let Some(Some(action)) = action {
            if action.repeats() {
                self.start_bind_repeat(action.clone());
            }
            self.run_action(action);
        }
        if let Some(action) = self.modifier_action.take() {
            self.run_action(action);
        }
        self.grab_check_modifiers();
    }

    /// Asks the input filter about a key. `None` if it passes the key on, else the action to run,
    /// if any.
    fn filter_key(
        &mut self,
        modifiers: &ModifiersState,
        handle: &KeysymHandle<'_>,
        pressed: bool,
    ) -> Option<Option<Action>> {
        let filter = self.input_filter()?;
        match filter.key(self, modifiers.into(), handle, pressed) {
            KeyVerdict::Pass => None,
            KeyVerdict::Consume => Some(None),
            KeyVerdict::Run(action) => Some(Some(action)),
        }
    }

    /// Runs `action` again while its key stays down. Every key event ends that.
    fn start_bind_repeat(&mut self, action: Action) {
        let (delay, rate) = (self.config.repeat_delay, self.config.repeat_rate);
        if rate <= 0 {
            return;
        }
        let interval = Duration::from_secs_f64(1.0 / f64::from(rate));
        let timer = Timer::from_duration(Duration::from_millis(delay as u64));
        let inserted = self.loop_handle.insert_source(timer, move |_, _, state| {
            if state.lock.is_active() {
                state.bind_repeat = None;
                return TimeoutAction::Drop;
            }
            state.run_action(action.clone());
            TimeoutAction::ToDuration(interval)
        });
        match inserted {
            Ok(token) => self.bind_repeat = Some(token),
            Err(err) => tracing::warn!(error = %err.error, "failed to repeat a bind"),
        }
    }

    /// For anything that can end a key press without a release, like leaving the VT.
    pub fn stop_bind_repeat(&mut self) {
        if let Some(token) = self.bind_repeat.take() {
            self.loop_handle.remove(token);
        }
    }

    /// A mouse moved, which only says how far. Clients get that as it is, for example a game that
    /// locked the pointer. What it does to the pointer depends on the constraint in force.
    pub fn on_pointer_delta(
        &mut self,
        delta: Point<f64, Logical>,
        delta_unaccel: Point<f64, Logical>,
        time: InputTime,
    ) {
        self.vwm_end_borrow();
        if let Some(filter) = self.input_filter()
            && filter.pointer_delta(self, delta, delta_unaccel) == Verdict::Consume
        {
            self.note_activity();
            return;
        }
        let Some(pointer) = self.seat.get_pointer() else {
            return;
        };
        let event = RelativeMotionEvent {
            delta,
            delta_unaccel,
            time,
        };
        let location = pointer.current_location();
        // `move_pointer` sends it along with the new position, in one frame.
        self.pending_relative = Some(event);

        match self.active_constraint() {
            Some(Constraint::Locked) => self.note_activity(),
            Some(Constraint::Confined(surface, region)) => {
                let target = location + delta;
                let candidates = [
                    target,
                    (target.x, location.y).into(),
                    (location.x, target.y).into(),
                ];
                let allowed = candidates.into_iter().find(|candidate| {
                    self.pointer_target(*candidate)
                        .is_some_and(|(under, origin)| {
                            let local = (*candidate - origin).to_i32_floor();
                            under == surface
                                && region.as_ref().is_none_or(|region| region.contains(local))
                        })
                });
                match allowed {
                    Some(allowed) => self.on_pointer_motion(allowed, time),
                    None => self.note_activity(),
                }
            }
            None => self.on_pointer_motion(location + delta, time),
        }
        // The pointer did not move (locked, at the edge of the screen, or a filter took the
        // position): the relative motion still counts, in a frame of its own.
        if let Some(event) = self.pending_relative.take() {
            let under = self.pointer_target(pointer.current_location());
            pointer.relative_motion(self, under, &event);
            pointer.frame(self);
        }
    }

    /// An absolute device (the host's cursor in the nested backend) is at `location`. While a
    /// constraint holds the pointer, the way from its last position is a relative motion: a game
    /// that locked the pointer gets motion it can use, and the pointer stays put or confined.
    pub fn on_pointer_absolute(&mut self, location: Point<f64, Logical>, time: InputTime) {
        // The user's own input takes the keyboard and the pointer back from a parked window
        // first (see `crate::vwm::park`); keys typed into that window do not come this way.
        self.vwm_end_borrow();
        let last = self.last_absolute.replace(location);
        match last {
            Some(last) if self.active_constraint().is_some() => {
                let delta = location - last;
                self.on_pointer_delta(delta, delta, time);
            }
            _ => self.on_pointer_motion(location, time),
        }
    }

    /// What holds the pointer back right now.
    pub(crate) fn active_constraint(&self) -> Option<Constraint> {
        let pointer = self.seat.get_pointer()?;
        let surface = pointer.current_focus()?;
        with_pointer_constraint(&surface, &pointer, |constraint| {
            match &*constraint.filter(|constraint| constraint.is_active())? {
                PointerConstraint::Locked(_) => Some(Constraint::Locked),
                PointerConstraint::Confined(confined) => Some(Constraint::Confined(
                    surface.clone(),
                    confined.region().cloned(),
                )),
            }
        })
    }

    pub fn on_pointer_motion(&mut self, location: Point<f64, Logical>, time: InputTime) {
        self.note_activity();
        if let Some(filter) = self.input_filter()
            && filter.pointer_motion(self, location) == Verdict::Consume
        {
            return;
        }
        let Some(pointer) = self.seat.get_pointer() else {
            return;
        };
        let location = self.move_pointer(location, time);
        if let Some(monitor) = self.monitor_at(location)
            && monitor != self.active_monitor
        {
            self.active_monitor = monitor;
            // The keyboard of a locked session follows to the lock surface of this monitor.
            self.update_keyboard_focus();
        }

        if self.grab_motion(location) {
            // A plugin has the mouse, the focus stays where it was.
        } else if self.drag.is_some() {
            self.drag_motion(location);
        } else if self.config.sloppy_focus
            && !pointer.is_grabbed()
            && self.input_router().is_none()
            && let Some(window) = self.window_at(location)
            && self.focused.as_ref() != Some(&window)
        {
            self.focus_window(Some(window), false);
        }
    }

    /// A press focuses and raises the window under the pointer, or gives a layer surface that
    /// wants it the keyboard. If a mouse bind applies, it starts a drag instead of reaching the
    /// client. A press that ends a popup grab does all of that too, once the grab is over.
    pub fn on_pointer_button(&mut self, button: u32, state: ButtonState, time: InputTime) {
        // The user's own input takes the keyboard and the pointer back from a parked window
        // first (see `crate::vwm::park`); keys typed into that window do not come this way.
        self.vwm_end_borrow();
        self.note_activity();
        let Some(pointer) = self.seat.get_pointer() else {
            return;
        };
        let serial = SERIAL_COUNTER.next_serial();
        let pressed = state == ButtonState::Pressed;
        if pressed {
            self.last_press = serial;
        }
        if button == BTN_LEFT {
            self.left_held = pressed;
        }
        if let Some(filter) = self.input_filter()
            && filter.pointer_button(self, button, pressed) == Verdict::Consume
        {
            if pressed {
                self.swallowed_buttons.push(button);
            } else {
                self.swallowed_buttons.retain(|other| *other != button);
            }
            return;
        }
        // The press went to the filter, which is gone now: the client never saw it.
        if !pressed && let Some(index) = self.swallowed_buttons.iter().position(|b| *b == button) {
            self.swallowed_buttons.swap_remove(index);
            return;
        }
        if self.grab_button(button, pressed) {
            return;
        }
        let popup_grab = self.popup_grab.is_some();
        // A filter that routes the input focuses on its own; the layout's clicks do not apply.
        let routed = self.input_router().is_some();
        if pressed && !pointer.is_grabbed() && !routed {
            self.press(Some(button), serial);
        }
        pointer.button(
            self,
            &ButtonEvent {
                button,
                state,
                serial,
                time,
            },
        );
        pointer.frame(self);
        if !pointer.is_grabbed() {
            self.finish_drag();
            // A click grab leaves the focus on its client, wherever the pointer went meanwhile.
            self.update_pointer_focus();
            if pressed && popup_grab {
                // The client has this press already, so no bind can claim it.
                self.end_popup_grab();
                if !routed {
                    self.press(None, serial);
                }
            }
        }
    }

    /// What a press does apart from reaching the client. `button` is the one binds may claim.
    fn press(&mut self, button: Option<u32>, serial: Serial) {
        let Some(pointer) = self.seat.get_pointer() else {
            return;
        };
        match self.under(pointer.current_location()).map(|under| under.0) {
            Some(Target::Window(window)) => {
                self.set_focus(Some(window.clone()));
                let modifiers = self
                    .seat
                    .get_keyboard()
                    .map(|keyboard| (&keyboard.modifier_state()).into());
                if let (Some(button), Some(modifiers)) = (button, modifiers)
                    && let Some(action) = self.config.action_for_button(modifiers, button)
                {
                    self.start_mouse_drag(window, action, button, serial);
                }
            }
            Some(Target::Layer(layer)) if layer.can_receive_keyboard_focus() => {
                self.layer_focus = Some(layer);
                self.update_keyboard_focus();
            }
            Some(Target::Lock) => {}
            _ => {
                self.layer_focus = None;
                self.update_keyboard_focus();
            }
        }
    }

    /// A bound wheel never scrolls, but it acts only once per `axis_bind_timeout`: one notch of a
    /// fine wheel or a swipe arrives as many events.
    fn axis_bind(&mut self, scroll: &Scroll) -> bool {
        let Some(direction) = scroll.direction() else {
            return false;
        };
        let Some(keyboard) = self.seat.get_keyboard() else {
            return false;
        };
        if self.lock.is_active() {
            return false;
        }
        let modifiers = (&keyboard.modifier_state()).into();
        let Some(action) = self.config.action_for_axis(modifiers, direction).cloned() else {
            return false;
        };
        let timeout = Duration::from_millis(self.config.axis_bind_timeout as u64);
        let now = Instant::now();
        if self
            .last_axis_bind
            .is_none_or(|last| now.duration_since(last) >= timeout)
        {
            self.last_axis_bind = Some(now);
            self.run_action(action);
        }
        true
    }

    pub fn on_pointer_axis(&mut self, scroll: Scroll) {
        // The user's own input takes the keyboard and the pointer back from a parked window
        // first (see `crate::vwm::park`); keys typed into that window do not come this way.
        self.vwm_end_borrow();
        self.note_activity();
        if let Some(filter) = self.input_filter()
            && filter.pointer_axis(self, &scroll) == Verdict::Consume
        {
            return;
        }
        if self.axis_bind(&scroll) {
            return;
        }
        let frame = scroll.axis_frame();
        let Some(pointer) = self.seat.get_pointer() else {
            return;
        };
        pointer.axis(self, frame);
        pointer.frame(self);
        self.stats.wheel();
    }
}

/// What a pointer constraint does.
pub(crate) enum Constraint {
    Locked,
    /// The surface and the part of it that the pointer stays in.
    Confined(WlSurface, Option<RegionAttributes>),
}

/// One scroll event. Each axis has a continuous amount and steps of 1/120 of a wheel notch.
#[derive(Debug, Clone, Copy)]
pub struct Scroll {
    pub source: AxisSource,
    pub time: InputTime,
    pub horizontal: (Option<f64>, Option<f64>),
    pub vertical: (Option<f64>, Option<f64>),
}

impl Scroll {
    /// The scroll as a client gets it: the amount (from the notches if there is none) and the
    /// notches of both axes, and the stop of a finger that left the touchpad.
    pub fn axis_frame(&self) -> AxisFrame {
        let mut frame = AxisFrame::new(self.time).source(self.source);
        for (axis, amount, discrete) in [
            (Axis::Horizontal, self.horizontal.0, self.horizontal.1),
            (Axis::Vertical, self.vertical.0, self.vertical.1),
        ] {
            let value = amount
                .or(discrete.map(|v120| v120 * 15.0 / 120.0))
                .unwrap_or(0.0);
            if value != 0.0 {
                frame = frame.value(axis, value);
                if let Some(discrete) = discrete {
                    frame = frame.v120(axis, discrete as i32);
                }
            }
            if self.source == AxisSource::Finger && amount == Some(0.0) {
                frame = frame.stop(axis);
            }
        }
        frame
    }

    pub fn new(source: AxisSource, time: InputTime) -> Self {
        Self {
            source,
            time,
            horizontal: (None, None),
            vertical: (None, None),
        }
    }

    /// Where this scrolls to, up or down if it does both.
    pub fn direction(&self) -> Option<Direction> {
        let value = |(amount, v120): (Option<f64>, Option<f64>)| {
            amount.or(v120).filter(|value| *value != 0.0)
        };
        match (value(self.vertical), value(self.horizontal)) {
            (Some(value), _) if value < 0.0 => Some(Direction::Up),
            (Some(_), _) => Some(Direction::Down),
            (None, Some(value)) if value < 0.0 => Some(Direction::Left),
            (None, Some(_)) => Some(Direction::Right),
            (None, None) => None,
        }
    }

    pub fn set(&mut self, axis: Axis, amount: Option<f64>, v120: Option<f64>) {
        match axis {
            Axis::Horizontal => self.horizontal = (amount, v120),
            Axis::Vertical => self.vertical = (amount, v120),
        }
    }
}
