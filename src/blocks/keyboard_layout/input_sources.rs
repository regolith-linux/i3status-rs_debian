//! The current source of the session's input-source service.
//!
//! GNOME Flashback publishes the input sources of its X11 session on the session bus as
//! `org.gnome.Flashback.InputSources`, and regolith-inputd publishes the same service in sway.
//! The block shows the current source by its id in the `org.gnome.desktop.input-sources sources`
//! setting (`us`, `de+neo`, `mozc-jp`), as the keyboard-layout blocklet of Regolith's X11 bar
//! does.

use super::*;
use tokio::process::Command;
use zbus::proxy::{CacheProperties, OwnerChangedStream};
use zbus::zvariant::{OwnedValue, Value as ZValue};

make_log_macro!(debug, "keyboard_layout[input_sources]");

pub(super) struct InputSources {
    proxy: FlashbackInputSourcesProxy<'static>,
    owner_changed: OwnerChangedStream<'static>,
    changed: ChangedStream,
}

impl InputSources {
    pub(super) async fn new() -> Result<Self> {
        let conn = new_dbus_connection().await?;
        let proxy = FlashbackInputSourcesProxy::builder(&conn)
            .cache_properties(CacheProperties::No)
            .build()
            .await
            .error("Failed to create InputSourcesProxy")?;
        // Subscribe before the first call, so that no change in between is missed. The service
        // doesn't have to be running: both streams follow its bus name.
        let owner_changed = proxy
            .inner()
            .receive_owner_changed()
            .await
            .error("Failed to follow the input-source service")?;
        let changed = proxy
            .receive_changed()
            .await
            .error("Failed to monitor the input-source service")?;
        Ok(Self {
            proxy,
            owner_changed,
            changed,
        })
    }

    /// The id of the current source, or `None` while the service isn't running or has no current
    /// source.
    pub(super) async fn current(&self) -> Option<String> {
        let (list, current) = match self.proxy.get_input_sources().await {
            Ok(reply) => reply,
            Err(err) => {
                debug!("no input source from the service: {err}");
                return None;
            }
        };
        let (position, short, _, _) = list.into_iter().find(|(_, _, _, active)| *active)?;
        let text = |key: &str| match current.get(key).map(|v| &**v) {
            Some(ZValue::Str(s)) => s.as_str().to_owned(),
            _ => String::new(),
        };
        let sources = configured_sources().await;
        Some(
            source_id(&sources, position, &text("layout"), &text("layout-variant"))
                .unwrap_or(short),
        )
    }

    /// Wait until the service changes its sources or its current source, appears, leaves or is
    /// replaced.
    pub(super) async fn wait_for_change(&mut self) -> Result<()> {
        select! {
            signal = self.changed.next() => {
                signal.error("The input-source service's signal stream ended")?;
            }
            owner = self.owner_changed.next() => {
                owner.error("The input-source service's owner stream ended")?;
            }
        }
        Ok(())
    }
}

/// The `(type, id)` pairs of the `sources` setting, empty when it can't be read.
async fn configured_sources() -> Vec<(String, String)> {
    match Command::new("gsettings")
        .args(["get", "org.gnome.desktop.input-sources", "sources"])
        .output()
        .await
    {
        Ok(output) if output.status.success() => {
            parse_sources(&String::from_utf8_lossy(&output.stdout))
        }
        Ok(output) => {
            debug!(
                "gsettings failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            Vec::new()
        }
        Err(err) => {
            debug!("could not run gsettings: {err}");
            Vec::new()
        }
    }
}

/// The id of the current source in `sources`.
///
/// regolith-inputd gives each listed source its position in `sources`. GNOME Flashback numbers
/// the sources it could load instead, which is the same position when it loaded all of them. So
/// the position is taken when it points at a source that the current keyboard layout doesn't
/// contradict; otherwise the layout is looked up among the keyboard layouts of `sources`.
fn source_id(
    sources: &[(String, String)],
    position: u32,
    layout: &str,
    variant: &str,
) -> Option<String> {
    let xkb = match (layout, variant) {
        ("", _) => None,
        (layout, "") => Some(layout.to_owned()),
        (layout, variant) => Some(format!("{layout}+{variant}")),
    };
    if let Some((kind, id)) = usize::try_from(position).ok().and_then(|p| sources.get(p))
        && (kind != "xkb" || xkb.as_ref().is_none_or(|xkb| xkb == id))
    {
        return Some(id.clone());
    }
    let xkb = xkb?;
    Some(
        sources
            .iter()
            .find(|(kind, id)| kind == "xkb" && *id == xkb)
            .map_or(xkb, |(_, id)| id.clone()),
    )
}

/// The `(type, id)` pairs of an `a(ss)` value as `gsettings get` prints it:
/// `[('xkb', 'us'), ('ibus', 'mozc-jp')]`, or `@a(ss) []` when it is empty.
fn parse_sources(text: &str) -> Vec<(String, String)> {
    let mut chars = text.chars().peekable();
    let mut sources = Vec::new();
    while let Some(c) = chars.next() {
        if c != '(' {
            continue;
        }
        let Some(kind) = gvariant_string(&mut chars) else {
            break;
        };
        let Some(id) = gvariant_string(&mut chars) else {
            break;
        };
        sources.push((kind, id));
    }
    sources
}

/// The next string of a GVariant text, after any blanks and commas: in single quotes, or in
/// double quotes when it contains a single quote, with backslash escapes.
fn gvariant_string(chars: &mut std::iter::Peekable<std::str::Chars>) -> Option<String> {
    while chars.next_if(|c| c.is_whitespace() || *c == ',').is_some() {}
    let quote = chars.next_if(|c| *c == '\'' || *c == '"')?;
    let mut s = String::new();
    loop {
        match chars.next()? {
            '\\' => s.push(match chars.next()? {
                'n' => '\n',
                't' => '\t',
                c => c,
            }),
            c if c == quote => return Some(s),
            c => s.push(c),
        }
    }
}

#[zbus::proxy(
    interface = "org.gnome.Flashback.InputSources",
    default_service = "org.gnome.Flashback.InputSources",
    default_path = "/org/gnome/Flashback/InputSources"
)]
trait FlashbackInputSources {
    /// The sources (position, short name, name, whether it is the current one) and a description
    /// of the current source.
    fn get_input_sources(
        &self,
    ) -> zbus::Result<(
        Vec<(u32, String, String, bool)>,
        HashMap<String, OwnedValue>,
    )>;

    #[zbus(signal)]
    fn changed(&self) -> zbus::Result<()>;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sources(list: &[(&str, &str)]) -> Vec<(String, String)> {
        list.iter()
            .map(|(k, i)| ((*k).to_owned(), (*i).to_owned()))
            .collect()
    }

    #[test]
    fn parses_the_sources_setting() {
        assert_eq!(
            parse_sources("[('xkb', 'us'), ('xkb', 'de+neo'), ('ibus', 'mozc-jp')]\n"),
            sources(&[("xkb", "us"), ("xkb", "de+neo"), ("ibus", "mozc-jp")])
        );
        assert_eq!(parse_sources("@a(ss) []\n"), sources(&[]));
        assert_eq!(parse_sources(""), sources(&[]));
        // Double quotes around a single quote, escapes and brackets inside strings.
        assert_eq!(
            parse_sources(r#"[('ibus', "it's"), ('xkb', 'a\\b(c)'), ('ibus', 'x\'y')]"#),
            sources(&[("ibus", "it's"), ("xkb", r"a\b(c)"), ("ibus", "x'y")])
        );
        // An unterminated entry ends the list.
        assert_eq!(
            parse_sources("[('xkb', 'us'), ('xkb', 'de"),
            sources(&[("xkb", "us")])
        );
    }

    #[test]
    fn position_names_the_source() {
        let list = sources(&[("xkb", "us"), ("xkb", "de+neo"), ("ibus", "mozc-jp")]);
        assert_eq!(source_id(&list, 1, "de", "neo"), Some("de+neo".into()));
        assert_eq!(source_id(&list, 0, "us", ""), Some("us".into()));
        // An input method is named by its id, whatever keyboard layout it uses.
        assert_eq!(source_id(&list, 2, "jp", ""), Some("mozc-jp".into()));
        // Without a layout in the reply, the position alone decides.
        assert_eq!(source_id(&list, 1, "", ""), Some("de+neo".into()));
    }

    #[test]
    fn layout_decides_when_the_position_does_not_fit() {
        // GNOME Flashback skipped a source it couldn't load, so its numbers are shifted.
        let list = sources(&[("ibus", "broken"), ("xkb", "us"), ("xkb", "fr+azerty")]);
        assert_eq!(
            source_id(&list, 1, "fr", "azerty"),
            Some("fr+azerty".into())
        );
        // A position past the end of the setting (the setting changed since).
        assert_eq!(source_id(&list, 7, "us", ""), Some("us".into()));
        // A layout that isn't in the setting is shown as the setting would write it.
        assert_eq!(source_id(&list, 7, "de", "neo"), Some("de+neo".into()));
        // Nothing to go by.
        assert_eq!(source_id(&list, 7, "", ""), None);
        assert_eq!(source_id(&[], 0, "", ""), None);
    }
}
