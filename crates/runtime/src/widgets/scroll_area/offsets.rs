use std::cell::RefCell;
use std::collections::HashMap;

thread_local! {
    // how far each scroll area has moved, kept apart from the widgets that are rebuilt each redraw
    static OFFSETS: RefCell<HashMap<&'static str, f32>> = RefCell::new(HashMap::new());
}

pub fn get(id: &'static str) -> f32 {
    OFFSETS.with_borrow(|offsets| offsets.get(id).copied().unwrap_or(0.0))
}

pub fn set(id: &'static str, offset: f32) {
    OFFSETS.with_borrow_mut(|offsets| {
        offsets.insert(id, offset);
    });
}

pub(crate) fn forget_prefixed(prefix: &str) {
    OFFSETS.with_borrow_mut(|offsets| {
        offsets.retain(|id, _| !id.starts_with(prefix));
        if offsets.is_empty() {
            *offsets = HashMap::new();
        } else {
            offsets.shrink_to_fit();
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forget_prefixed_drops_matching_keys_and_keeps_others() {
        set("settings appearance", 120.0);
        set("strip workspaces", 48.0);

        forget_prefixed("settings ");

        assert_eq!(get("settings appearance"), 0.0);
        assert_eq!(get("strip workspaces"), 48.0);

        forget_prefixed("strip ");
        assert_eq!(get("strip workspaces"), 0.0);
    }
}
