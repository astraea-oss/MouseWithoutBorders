//! The desktop's own file chooser, through the XDG portal, so the tray works
//! the same under any desktop and in sandboxes.

use std::{collections::HashMap, path::PathBuf};

use anyhow::{Context, Result};
use futures_util::StreamExt;
use zbus::{
    MatchRule, MessageStream,
    message::Type as MessageType,
    zvariant::{OwnedValue, Value},
};

/// Asks the user for files; empty if they cancelled.
pub(crate) async fn pick_files(title: &str) -> Result<Vec<PathBuf>> {
    let connection = zbus::Connection::session()
        .await
        .context("no session bus")?;
    let token = format!(
        "hyprkvm{}",
        std::process::id() ^ (crate::files_hub::unix_ms() as u32)
    );
    let sender = connection
        .unique_name()
        .context("no bus name")?
        .trim_start_matches(':')
        .replace('.', "_");
    let path = format!("/org/freedesktop/portal/desktop/request/{sender}/{token}");
    // Subscribe before asking, so the answer can't arrive first.
    let rule = MatchRule::builder()
        .msg_type(MessageType::Signal)
        .interface("org.freedesktop.portal.Request")?
        .member("Response")?
        .path(path.as_str())?
        .build();
    let mut responses = MessageStream::for_match_rule(rule, &connection, Some(4)).await?;
    let mut options: HashMap<&str, Value> = HashMap::new();
    options.insert("handle_token", Value::from(token.as_str()));
    options.insert("multiple", Value::from(true));
    connection
        .call_method(
            Some("org.freedesktop.portal.Desktop"),
            "/org/freedesktop/portal/desktop",
            Some("org.freedesktop.portal.FileChooser"),
            "OpenFile",
            &("", title, options),
        )
        .await
        .context("the file chooser portal isn't available")?;
    let message = responses
        .next()
        .await
        .context("the file chooser closed without answering")??;
    let (response, results): (u32, HashMap<String, OwnedValue>) = message.body().deserialize()?;
    if response != 0 {
        return Ok(Vec::new());
    }
    let uris: Vec<String> = results
        .get("uris")
        .and_then(|uris| Vec::<String>::try_from(uris.try_clone().ok()?).ok())
        .unwrap_or_default();
    Ok(uris
        .iter()
        .filter_map(|uri| match edge_media::ArtSource::classify(uri) {
            edge_media::ArtSource::File(path) => Some(PathBuf::from(path)),
            _ => None,
        })
        .collect())
}
