//! Clipboard, primary selection and drag and drop between clients.

use std::os::fd::OwnedFd;

use smithay::{
    input::{
        Seat,
        dnd::{DnDGrab, DndGrabHandler, DndTarget, GrabType, Source},
        pointer::Focus,
    },
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    utils::{Logical, Point, Serial},
    wayland::selection::{
        SelectionHandler, SelectionSource, SelectionTarget,
        data_device::{DataDeviceHandler, DataDeviceState, WaylandDndGrabHandler},
        primary_selection::{PrimarySelectionHandler, PrimarySelectionState},
        wlr_data_control::{DataControlHandler, DataControlState},
    },
};

use crate::Wirbel;

impl Wirbel {
    /// Tells the X server what the Wayland side holds, now or once there is a server.
    pub(crate) fn offer_to_x11(&mut self, target: SelectionTarget, types: Option<Vec<String>>) {
        match target {
            SelectionTarget::Clipboard => self.xwayland.clipboard = types.clone(),
            SelectionTarget::Primary => self.xwayland.primary = types.clone(),
        }
        if let Some(xwm) = self.xwm.as_mut()
            && let Err(err) = xwm.new_selection(target, types)
        {
            tracing::warn!(?err, ?target, "failed to offer the selection to X11");
        }
    }
}

impl SelectionHandler for Wirbel {
    type SelectionUserData = crate::vwm::clip::Held;

    /// X11 clients get to see what Wayland clients copied.
    fn new_selection(
        &mut self,
        target: SelectionTarget,
        source: Option<SelectionSource>,
        _seat: Seat<Self>,
    ) {
        if let Some(shadow) = self
            .shadow
            .as_mut()
            .filter(|_| target == SelectionTarget::Clipboard)
        {
            shadow.clipboard += 1;
        }
        self.offer_to_x11(target, source.map(|source| source.mime_types()));
    }

    /// A Wayland client pastes what an X11 client copied.
    fn send_selection(
        &mut self,
        target: SelectionTarget,
        mime_type: String,
        fd: OwnedFd,
        _seat: Seat<Self>,
        held: &crate::vwm::clip::Held,
    ) {
        // Text the compositor holds itself, see `crate::vwm::clip`.
        if let Some(text) = held {
            crate::vwm::clip::write_out(fd, text.clone());
            return;
        }
        if let Some(xwm) = self.xwm.as_mut()
            && let Err(err) = xwm.send_selection(target, mime_type, fd)
        {
            tracing::warn!(?err, ?target, "failed to fetch the selection from X11");
        }
    }
}

impl DataDeviceHandler for Wirbel {
    fn data_device_state(&mut self) -> &mut DataDeviceState {
        &mut self.data_device_state
    }
}

impl PrimarySelectionHandler for Wirbel {
    fn primary_selection_state(&mut self) -> &mut PrimarySelectionState {
        &mut self.primary_selection_state
    }
}

// Clipboard managers. Reads and writes the same selection as the two above.
impl DataControlHandler for Wirbel {
    fn data_control_state(&mut self) -> &mut DataControlState {
        &mut self.data_control_state
    }
}

impl WaylandDndGrabHandler for Wirbel {
    fn dnd_requested<S: Source>(
        &mut self,
        source: S,
        icon: Option<WlSurface>,
        seat: Seat<Self>,
        serial: Serial,
        _kind: GrabType,
    ) {
        let Some(pointer) = seat.get_pointer() else {
            return;
        };
        let Some(start) = pointer.grab_start_data() else {
            return;
        };
        self.dnd_icon = icon;
        self.dnd_offset = Point::default();
        let grab = DnDGrab::new_pointer(&self.display_handle, start, source, seat);
        pointer.set_grab(self, grab, serial, Focus::Keep);
    }
}

impl DndGrabHandler for Wirbel {
    fn dropped(
        &mut self,
        _target: Option<DndTarget<'_, Self>>,
        _validated: bool,
        _seat: Seat<Self>,
        _location: Point<f64, Logical>,
    ) {
        self.dnd_icon = None;
    }

    fn cancelled(&mut self, _seat: Seat<Self>, _location: Point<f64, Logical>) {
        self.dnd_icon = None;
    }
}
