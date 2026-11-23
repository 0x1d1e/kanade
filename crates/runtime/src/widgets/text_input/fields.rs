use std::cell::RefCell;
use std::collections::HashMap;

use super::field::Field;

thread_local! {
    // what each text input holds, kept apart from the widgets that are rebuilt each redraw
    static FIELDS: RefCell<HashMap<&'static str, Field>> = RefCell::new(HashMap::new());
}

pub fn get(id: &'static str) -> Field {
    FIELDS.with_borrow(|fields| fields.get(id).cloned().unwrap_or_default())
}

pub fn set(id: &'static str, field: Field) {
    FIELDS.with_borrow_mut(|fields| {
        fields.insert(id, field);
    });
}

// no input is composing any more: the input method went away, or left the input
pub fn end_composition() {
    FIELDS.with_borrow_mut(|fields| {
        for field in fields.values_mut() {
            field.preedit = None;
        }
    });
}

pub(crate) fn forget_prefixed(prefix: &str) {
    FIELDS.with_borrow_mut(|fields| {
        fields.retain(|id, _| !id.starts_with(prefix));
        if fields.is_empty() {
            *fields = HashMap::new();
        } else {
            fields.shrink_to_fit();
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forget_prefixed_drops_matching_keys_and_keeps_others() {
        set(
            "settings search",
            Field {
                text: String::from("font"),
                ..Field::default()
            },
        );
        set(
            "launcher search",
            Field {
                text: String::from("term"),
                ..Field::default()
            },
        );

        forget_prefixed("settings ");

        assert_eq!(get("settings search").text, "");
        assert_eq!(get("launcher search").text, "term");

        forget_prefixed("launcher ");
        assert_eq!(get("launcher search").text, "");
    }
}
