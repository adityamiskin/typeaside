use atspi::{
    Role, State,
    proxy::{
        accessible::{AccessibleProxy, ObjectRefExt},
        bus::StatusProxy,
        hyperlink::HyperlinkProxy,
        proxy_ext::ProxyExt,
        text::TextProxy,
    },
    zbus::{self, proxy::CacheProperties},
};
use std::time::Duration;

/// Apps only join the accessibility bus when it is enabled, and only at launch.
pub(crate) fn enable() {
    let Some(runtime) = runtime() else { return };
    let enabled = runtime.block_on(async {
        let session = zbus::Connection::session().await?;
        StatusProxy::new(&session).await?.set_is_enabled(true).await
    });
    if let Err(error) = enabled {
        eprintln!("typeaside: cannot enable accessibility: {error}");
    }
}

pub(super) struct FocusedElement {
    runtime: tokio::runtime::Runtime,
    element: AccessibleProxy<'static>,
    block: Block,
}

impl FocusedElement {
    pub fn capture() -> Option<Self> {
        let runtime = runtime()?;
        let (element, block) = runtime.block_on(async {
            tokio::time::timeout(Duration::from_millis(500), focused())
                .await
                .ok()?
        })?;
        Some(Self {
            runtime,
            element,
            block,
        })
    }

    pub fn is_focused(&self) -> bool {
        self.wait(async { self.element.get_state().await.ok() })
            .is_some_and(|state| state.contains(State::Focused))
    }

    pub fn value(&self) -> Option<String> {
        self.wait(self.block.value())
    }

    /// UTF-16 start and length.
    pub fn selection(&self) -> Option<(usize, usize)> {
        let (value, (start, end)) = self.wait(async {
            let value = self.block.value().await?;
            if value.is_empty() {
                return Some((value, (0, 0)));
            }
            // atspi-proxies calls GetNselections, which Chromium rejects; an empty range means no selection.
            let range = match self.block.text.get_selection(0).await {
                Ok((start, end)) if start != end => (start, end),
                _ => {
                    let caret = self.block.text.caret_offset().await.ok()?;
                    (caret, caret)
                }
            };
            Some((value, range))
        })?;
        // AT-SPI offsets count characters, the shared code counts UTF-16 units.
        let utf16 = |offset: i32| {
            let offset = usize::try_from(offset).ok()?;
            (value.chars().count() >= offset)
                .then(|| value.chars().take(offset).map(char::len_utf16).sum())
        };
        let (start, end) = (utf16(start.min(end))?, utf16(start.max(end))?);
        Some((start, end - start))
    }

    fn wait<T>(&self, future: impl Future<Output = Option<T>>) -> Option<T> {
        self.runtime.block_on(async {
            tokio::time::timeout(Duration::from_millis(500), future)
                .await
                .ok()?
        })
    }
}

/// The element whose text holds the caret.
pub(crate) struct Block {
    pub node: AccessibleProxy<'static>,
    pub text: TextProxy<'static>,
}

impl Block {
    /// Browsers give each paragraph of a rich text box its own element. The box itself only
    /// reads as one U+FFFC per paragraph, so follow those down to the caret.
    pub async fn at_caret(node: AccessibleProxy<'static>) -> Option<Self> {
        let connection = crate::text_injector::atspi_connection().await.ok()?;
        let text = node.proxies().await.ok()?.text().await.ok()?;
        let mut block = Self { node, text };
        for _ in 0..16 {
            let Some(child) = block.embedded_at_caret(connection).await else {
                break;
            };
            block = child;
        }
        Some(block)
    }

    async fn embedded_at_caret(&self, connection: &'static zbus::Connection) -> Option<Self> {
        let caret = self.text.caret_offset().await.ok()?;
        if self.text.get_text(caret, caret + 1).await.ok()? != "\u{FFFC}" {
            return None;
        }
        let before = self.text.get_text(0, caret).await.ok()?;
        let index = before.chars().filter(|c| *c == '\u{FFFC}').count();
        let links = self.node.proxies().await.ok()?.hypertext().await.ok()?;
        let link = links.get_link(i32::try_from(index).ok()?).await.ok()?;
        let link = HyperlinkProxy::builder(connection)
            .destination(link.name_as_str()?.to_owned())
            .ok()?
            .path(link.path_as_str().to_owned())
            .ok()?
            .cache_properties(CacheProperties::No)
            .build()
            .await
            .ok()?;
        let node = link.get_object(0).await.ok()?;
        let node = node.into_accessible_proxy(connection).await.ok()?;
        let text = node.proxies().await.ok()?.text().await.ok()?;
        (text.caret_offset().await.ok()? >= 0).then_some(Self { node, text })
    }

    pub async fn value(&self) -> Option<String> {
        let length = self.text.character_count().await.ok()?;
        let value = self.text.get_text(0, length).await.ok()?;
        if self.is_blank().await {
            return Some(String::new());
        }
        Some(value)
    }

    /// CSS placeholders and list bullets read as text, but unlike typed text they aren't editable.
    async fn is_blank(&self) -> bool {
        let children = self.node.get_children().await.unwrap_or_default();
        let connection = self.node.inner().connection();
        for child in &children {
            let Ok(child) = child.clone().into_accessible_proxy(connection).await else {
                return false;
            };
            let generated = match child.get_state().await {
                Ok(state) if state.contains(State::Editable) => false,
                Ok(_) => {
                    child
                        .get_role()
                        .await
                        .is_ok_and(|role| role == Role::Static)
                        || child.get_attributes().await.is_ok_and(|attributes| {
                            attributes
                                .get("tag")
                                .is_some_and(|tag| tag.starts_with("::"))
                        })
                }
                Err(_) => return false,
            };
            if !generated && child.name().await.ok().as_deref() != Some("\n") {
                return false;
            }
        }
        !children.is_empty()
    }
}

fn runtime() -> Option<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .ok()
}

async fn focused() -> Option<(AccessibleProxy<'static>, Block)> {
    let connection = crate::text_injector::atspi_connection().await.ok()?;
    let registry = AccessibleProxy::builder(connection)
        .destination("org.a11y.atspi.Registry")
        .ok()?
        .cache_properties(CacheProperties::No)
        .build()
        .await
        .ok()?;
    for application in registry.get_children().await.ok()? {
        let Ok(application) = application.into_accessible_proxy(connection).await else {
            continue;
        };
        // Chromium hides web content until an assistive tool asks for attributes.
        let _ = application.get_attributes().await;
        for window in application.get_children().await.unwrap_or_default() {
            let Ok(window) = window.into_accessible_proxy(connection).await else {
                continue;
            };
            if window
                .get_state()
                .await
                .is_ok_and(|state| state.contains(State::Active))
            {
                return editable(connection, window).await;
            }
        }
    }
    None
}

async fn editable(
    connection: &'static zbus::Connection,
    window: AccessibleProxy<'static>,
) -> Option<(AccessibleProxy<'static>, Block)> {
    // Collection would be one call, but Chromium answers it with nothing once unlocked.
    let element = walk(connection, window).await?;
    if element.get_role().await.ok()? == Role::PasswordText {
        return None;
    }
    let block = Block::at_caret(element.clone()).await?;
    Some((element, block))
}

async fn walk(
    connection: &'static zbus::Connection,
    window: AccessibleProxy<'static>,
) -> Option<AccessibleProxy<'static>> {
    let mut stack = vec![window];
    for _ in 0..2000 {
        let node = stack.pop()?;
        let Ok(state) = node.get_state().await else {
            continue;
        };
        // Chromium also marks the focused field's document as focused.
        if state.contains(State::Focused) && state.contains(State::Editable) {
            return Some(node);
        }
        if !state.contains(State::Showing) {
            continue;
        }
        for child in node
            .get_children()
            .await
            .unwrap_or_default()
            .into_iter()
            .rev()
        {
            if let Ok(child) = child.into_accessible_proxy(connection).await {
                stack.push(child);
            }
        }
    }
    None
}
