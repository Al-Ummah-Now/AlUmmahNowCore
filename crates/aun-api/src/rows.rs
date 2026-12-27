//! List rows as the server sends them: one row this version cannot read never takes the list with it.

use std::collections::BTreeMap;

use serde::Deserialize;
use serde::de::{DeserializeOwned, Deserializer, Error as _};
use serde_json::Value;

/// For `#[serde(deserialize_with)]` on a list. Leaves out and logs each row that cannot be read. When several rows
/// came and none can be read, the list itself is not what this version expects: that stays an error.
pub(crate) fn readable<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned,
{
    let rows = Vec::<Value>::deserialize(deserializer)?;
    let sent = rows.len();
    let mut items = Vec::with_capacity(sent);
    let mut last_error = None;
    for row in rows {
        match serde_json::from_value(row) {
            Ok(item) => items.push(item),
            Err(error) => {
                tracing::warn!(%error, row = std::any::type_name::<T>(), "leaving out an unreadable row");
                last_error = Some(error);
            }
        }
    }
    match last_error {
        Some(error) if items.is_empty() && sent > 1 => Err(D::Error::custom(format!(
            "none of the {sent} rows can be read: {error}"
        ))),
        _ => Ok(items),
    }
}

/// Feature flags: a value that is not a yes or no is left out, and reads as off.
pub(crate) fn flags<'de, D>(deserializer: D) -> Result<BTreeMap<String, bool>, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(BTreeMap::<String, Value>::deserialize(deserializer)?
        .into_iter()
        .filter_map(|(key, value)| Some((key, value.as_bool()?)))
        .collect())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use serde_json::json;

    use crate::duplicates::GroupsPage;
    use crate::events::CalendarEventsPage;
    use crate::playlists::PlaylistPage;

    fn playlist(id: &str) -> serde_json::Value {
        json!({
            "id": id, "title": "Lessons", "name": "Lessons", "description": null, "userId": "u1", "channelId": "",
            "dateCreated": "2026-12-01T10:00:00.000Z", "dateModified": "2026-12-01T10:00:00.000Z",
            "videos": ["v1", "v2"], "videosCount": 2, "isPublic": false, "visibility": "private",
            "sortMode": "manual", "sortField": "added", "sortDirection": "desc"
        })
    }

    #[test]
    fn one_unreadable_playlist_leaves_the_others() {
        let mut broken = playlist("p2");
        broken["titleLocalized"] = json!({ "ar": null });
        let mut personal = playlist("p3");
        personal.as_object_mut().unwrap().remove("channelId");
        let page: PlaylistPage = serde_json::from_value(json!({
            "cursor": "", "limit": 50, "data": [playlist("p1"), broken, personal]
        }))
        .unwrap();
        let ids: Vec<_> = page.data.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, ["p1", "p3"]);
        assert_eq!(page.data[1].channel_id, "");
    }

    #[test]
    fn a_list_of_nothing_readable_is_an_error() {
        let page = |rows: serde_json::Value| {
            serde_json::from_value::<PlaylistPage>(json!({ "cursor": "", "data": rows }))
        };
        assert!(page(json!([{ "id": "p1" }, { "id": "p2" }])).is_err());
        assert!(page(json!([{ "id": "p1" }])).unwrap().data.is_empty());
        assert!(page(json!([])).unwrap().data.is_empty());
    }

    #[test]
    fn events_and_duplicate_groups_keep_their_readable_rows() {
        let events: CalendarEventsPage = serde_json::from_value(json!({
            "items": [
                { "streamId": "s1", "title": "Halqa", "eventType": null, "reminderCount": 0 },
                { "streamId": "s2", "title": null }
            ],
            "nextCursor": null
        }))
        .unwrap();
        assert_eq!(events.items.len(), 1);

        let groups: GroupsPage = serde_json::from_value(json!({
            "items": [{ "id": "g1" }], "nextCursor": null, "lastScannedAt": null, "activeJobs": [],
            "canBulkRemove": false
        }))
        .unwrap();
        assert!(groups.items.is_empty());
    }
}
