//! What the Dock shows on its tiles: the badge text, such as an unread count.

use std::collections::HashMap;

use crate::application::dock_pid;
use crate::ax::{self, Element};

/// Attributes read in a single batched AX round trip per Dock tile.
const TILE_ATTRIBUTES: [&str; 4] = [
    ax::SUBROLE,
    ax::IS_APPLICATION_RUNNING,
    ax::URL,
    ax::STATUS_LABEL,
];

/// The badge on each running application's Dock tile, keyed by bundle path.
///
/// Read from the Dock's own accessibility tree, which is the only place the
/// text is published. Empty until accessibility access is granted.
pub fn badges() -> HashMap<String, String> {
    dock_pid().map(badges_for_pid).unwrap_or_default()
}

/// Reads Dock tile badges for a known Dock PID using one batched AX request per
/// tile. Safe to call off the main thread.
pub fn badges_for_pid(pid: i32) -> HashMap<String, String> {
    let dock = Element::application(pid);
    let Some(list) = dock
        .elements(ax::CHILDREN)
        .into_iter()
        .find(|child| child.string(ax::ROLE).as_deref() == Some(ax::LIST_ROLE))
    else {
        return HashMap::new();
    };
    list.elements(ax::CHILDREN)
        .into_iter()
        .filter_map(|tile| {
            let [subrole, running, url, label]: [Option<_>; 4] =
                tile.values(&TILE_ATTRIBUTES).try_into().ok()?;
            if subrole.as_deref().and_then(ax::string_of).as_deref()
                != Some(ax::APPLICATION_DOCK_ITEM)
            {
                return None;
            }
            if !running.as_deref().and_then(ax::bool_of).unwrap_or(false) {
                return None;
            }
            let path = url.as_deref().and_then(ax::url_path_of)?;
            let label = label.as_deref().and_then(ax::string_of)?;
            Some((path.trim_end_matches('/').to_owned(), label))
        })
        .collect()
}
