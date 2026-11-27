//! Weston text-input-v1 activation and client-serial event translation.

// Rust guideline compliant 2026-10-07
use super::*;
use smithay::reexports::{
    wayland_protocols::wp::text_input::zv1::server::{
        zwp_text_input_manager_v1 as manager_v1, zwp_text_input_v1 as input_v1,
    },
    wayland_server::WEnum,
};

pub(super) fn edit(
    object: &ZwpTextInputV1,
    serial: u32,
    edit: TextEdit,
    context: Option<&TextContext>,
    preedit_range: (i32, i32),
) {
    // V1 indexes the entire deleted range relative to the original cursor.
    // An empty commit applies a deletion even for a preedit-only replacement.
    let mut deleting = false;
    if let (Some(range), Some(context)) = (&edit.replacement, context)
        && !range.is_empty()
    {
        object.delete_surrounding_text(
            range.start as i32 - context.cursor as i32,
            range.len() as u32,
        );
        deleting = true;
    }
    let committing = edit.commit.is_some() || deleting;
    if committing {
        object.commit_string(serial, edit.commit.unwrap_or_default());
    }
    if let Some((text, _)) = edit.preedit {
        object.preedit_cursor(preedit_range.0);
        if preedit_range.1 > preedit_range.0 {
            object.preedit_styling(
                preedit_range.0 as u32,
                (preedit_range.1 - preedit_range.0) as u32,
                input_v1::PreeditStyle::Selection,
            );
        }
        object.preedit_string(serial, text, String::new());
    } else if !committing {
        object.preedit_string(serial, String::new(), String::new());
    }
}

impl GlobalDispatch<ZwpTextInputManagerV1, ()> for state::State {
    fn bind(
        _: &mut Self,
        _: &DisplayHandle,
        _: &Client,
        object: New<ZwpTextInputManagerV1>,
        _: &(),
        init: &mut DataInit<'_, Self>,
    ) {
        init.init(object, ());
    }
}
impl Dispatch<ZwpTextInputManagerV1, ()> for state::State {
    fn request(
        state: &mut Self,
        _: &Client,
        manager: &ZwpTextInputManagerV1,
        request: manager_v1::Request,
        _: &(),
        _: &DisplayHandle,
        init: &mut DataInit<'_, Self>,
    ) {
        if let manager_v1::Request::CreateTextInput { id } = request {
            let object = init.init(id, ());
            if state.text_input.instances.len() >= MAX_INPUTS {
                manager.post_error(0u32, "native text input capacity exceeded");
                return;
            }
            state.text_input.instances.push(Instance {
                object: Object::V1(object),
                entered: None,
                serial: 0,
                editor: 0,
                revision: 0,
                enabled: false,
                preedit: false,
                current: Values::default(),
                pending: Pending::default(),
            });
        }
    }
}
impl Dispatch<ZwpTextInputV1, ()> for state::State {
    fn request(
        state: &mut Self,
        _: &Client,
        object: &ZwpTextInputV1,
        request: input_v1::Request,
        _: &(),
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        let key = Object::V1(object.clone());
        let inputs = &mut state.text_input;
        let Some(index) = inputs.instances.iter().position(|i| i.object == key) else {
            return;
        };
        let mapped = match request {
            input_v1::Request::Activate { seat, surface } => {
                if Seat::<Self>::from_resource(&seat).as_ref() != Some(&state.seat)
                    || inputs.focus.as_ref() != Some(&surface)
                    || !surface.id().same_client_as(&object.id())
                {
                    return;
                }
                if let Some(active) = inputs
                    .instances
                    .iter()
                    .position(|instance| instance.enabled)
                {
                    if active == index || matches!(inputs.instances[active].object, Object::V3(_)) {
                        return;
                    }
                    inputs.instances[active].leave();
                }
                let instance = &mut inputs.instances[index];
                if instance.entered.is_some() {
                    return;
                }
                instance.entered = Some(surface.clone());
                instance.pending = Pending {
                    enable: Some(true),
                    content: Some((input_v1::ContentHint::Default.bits(), 0)),
                    ..Pending::default()
                };
                object.enter(&surface);
                input::Request::Commit
            }
            input_v1::Request::Deactivate { seat } => {
                if Seat::<Self>::from_resource(&seat).as_ref() == Some(&state.seat) {
                    inputs.instances[index].leave();
                }
                return;
            }
            input_v1::Request::Reset => {
                inputs.instances[index].pending.external = true;
                input::Request::Commit
            }
            input_v1::Request::CommitState { serial } => {
                inputs.instances[index].serial = serial;
                input::Request::Commit
            }
            input_v1::Request::SetSurroundingText {
                text,
                cursor,
                anchor,
            } => input::Request::SetSurroundingText {
                text,
                cursor: i32::try_from(cursor).unwrap_or(-1),
                anchor: i32::try_from(anchor).unwrap_or(-1),
            },
            input_v1::Request::SetCursorRectangle {
                x,
                y,
                width,
                height,
            } => input::Request::SetCursorRectangle {
                x,
                y,
                width,
                height,
            },
            input_v1::Request::SetContentType { hint, purpose } => {
                let (Ok(hint), Ok(purpose)) = (hint.into_result(), purpose.into_result()) else {
                    object.post_error(0u32, "unknown v1 input hint or purpose");
                    return;
                };
                // V3 inserts PIN before the four calendar/terminal purposes.
                let purpose = match purpose {
                    input_v1::ContentPurpose::Date => input::ContentPurpose::Date as u32,
                    input_v1::ContentPurpose::Time => input::ContentPurpose::Time as u32,
                    input_v1::ContentPurpose::Datetime => input::ContentPurpose::Datetime as u32,
                    input_v1::ContentPurpose::Terminal => input::ContentPurpose::Terminal as u32,
                    other => other as u32,
                };
                input::Request::SetContentType {
                    hint: WEnum::from(hint.bits()),
                    purpose: WEnum::from(purpose),
                }
            }
            _ => return,
        };
        if inputs.request(&key, mapped).is_err() {
            object.post_error(0u32, "native text input exceeds hosted bounds");
        }
    }
    fn destroyed(state: &mut Self, _: ClientId, object: &ZwpTextInputV1, _: &()) {
        let key = Object::V1(object.clone());
        state.text_input.instances.retain(|i| i.object != key);
    }
}
