//! Portable placement and visibility for the two activity rails.

use serde_json::{Map, Value, json};

use super::SyncProjection;

/// Register kind for the entire layout, keeping moves across rails atomic.
pub const KIND: &str = "activity_layout";
/// There is one activity layout per settings document.
pub const ID: &str = "rails";
/// The existing settings key for the activity layout object.
const LAYOUT: &str = "activity_bar_layout";
/// Portable lists of entry IDs. Other settings keys belong to the local device.
const LISTS: [&str; 5] = [
    "left_top",
    "left_bottom",
    "right_top",
    "right_bottom",
    "hidden_items",
];
/// Whether the activity rails display text labels.
const LABELS: &str = "show_labels";

/// Projects known fields while leaving opaque future formats local.
pub(super) fn project(settings: &Value, projection: &mut SyncProjection) -> Result<(), String> {
    let mut settings = settings.clone();
    if crate::models::settings::panel_visibility::migrate_legacy_panel_visibility(&mut settings)
        .is_err()
    {
        return Ok(());
    }
    if let Some(layout) = settings.get("ui").and_then(|ui| ui.get(LAYOUT))
        && let Some(fields) = layout.as_object().and_then(portable_fields)
    {
        projection.complete.insert(KIND.into());
        // A fresh device should adopt an incoming layout without publishing a competing default.
        let default_hidden = crate::models::settings::panel_visibility::default_hidden_items();
        let only_default_hidden =
            fields.len() == 1 && fields.get("hidden_items") == Some(&json!(default_hidden));
        if !fields.is_empty() && !only_default_hidden {
            projection.record(KIND, ID, &json!({"value": fields}))?;
        }
    }
    Ok(())
}

/// Validates and applies the portable fields without overwriting unknown local settings.
pub fn apply(settings: &mut Value, incoming: &Value) -> Result<(), String> {
    let fields = incoming.as_object().ok_or("Invalid activity bar layout")?;
    let fields = portable_fields(fields)
        .filter(|portable| portable.len() == fields.len())
        .ok_or("Invalid activity bar layout fields")?;
    crate::models::settings::panel_visibility::migrate_legacy_panel_visibility(settings)?;
    let layout = settings
        .get_mut("ui")
        .and_then(|ui| ui.get_mut(LAYOUT))
        .and_then(Value::as_object_mut)
        .ok_or("Invalid local activity bar layout")?;
    for field in LISTS.into_iter().chain([LABELS]) {
        layout.remove(field);
    }
    layout.extend(fields);
    Ok(())
}

/// Copies only typed portable fields, preserving absent entries as defaults.
fn portable_fields(layout: &Map<String, Value>) -> Option<Map<String, Value>> {
    let mut fields = Map::new();
    for key in LISTS {
        if let Some(value) = layout.get(key) {
            if !value.as_array()?.iter().all(Value::is_string) {
                return None;
            }
            fields.insert(key.into(), value.clone());
        }
    }
    if let Some(value) = layout.get(LABELS) {
        fields.insert(LABELS.into(), Value::Bool(value.as_bool()?));
    }
    Some(fields)
}

#[cfg(test)]
mod tests {
    use super::{ID, KIND, apply, project};
    use crate::sync_schema::{SyncFieldId, SyncProjection, SyncResourceId};
    use serde_json::json;

    /// Layout round-trips between devices while retaining local extension keys and panel sizing.
    #[test]
    fn projects_legacy_layout_and_restores_only_toolbar_fields() {
        let source = json!({"ui": {"activity_bar_layout": {
            "right_top": ["fileExplorer", "futureTool"], "show_labels": true, "future": 17
        }, "show_remote_stats": false, "right_width": 640}});
        let mut projection = SyncProjection::default();
        project(&source, &mut projection).unwrap();
        let key = SyncFieldId::new(SyncResourceId::new(KIND, ID), "value").key();
        let incoming = projection.values[&key].decode().unwrap();
        let mut target = json!({"ui": {"activity_bar_layout": {
            "left_top": ["fileExplorer"], "future": 21
        }, "right_width": 300}});
        apply(&mut target, &incoming).unwrap();
        let layout = &target["ui"]["activity_bar_layout"];
        assert_eq!(layout["right_top"], json!(["fileExplorer", "futureTool"]));
        assert!(layout.get("left_top").is_none());
        assert_eq!(layout["show_labels"], true);
        assert!(
            layout["hidden_items"]
                .as_array()
                .unwrap()
                .contains(&json!("resourceMonitor"))
        );
        assert_eq!(layout["future"], 21);
        assert_eq!(target["ui"]["right_width"], 300);
        let before = target.clone();
        assert!(apply(&mut target, &json!({"right_top": [23]})).is_err());
        assert_eq!(target, before);
    }
}
