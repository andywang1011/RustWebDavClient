//! Minimal RFC 4918 `multistatus` parser built on roxmltree.
//!
//! WebDAV servers use different namespace prefixes (`d:`, `D:`, default), so we
//! match on the local name of each element instead of a fixed prefix.

use cpui::t;
use roxmltree::Node;

use super::error::DavError;
use super::model::DavItem;
use super::path::{decode_href, file_name};

pub(crate) const PROPFIND_BODY: &str = "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
<d:propfind xmlns:d=\"DAV:\"><d:prop>\
<d:displayname/><d:resourcetype/><d:getcontentlength/>\
<d:getlastmodified/><d:getcontenttype/><d:getetag/>\
</d:prop></d:propfind>";

/// Parse every `response` in a `multistatus` document.
pub(crate) fn parse_multistatus(body: &str) -> Result<Vec<DavItem>, DavError> {
    let doc = roxmltree::Document::parse(body)?;
    let root = doc.root_element();
    if root.tag_name().name() != "multistatus" {
        return Err(DavError::Protocol(
            t!("dav-xml-multistatus", actual = root.tag_name().name()).to_string(),
        ));
    }

    let mut items = Vec::new();
    for response in root
        .children()
        .filter(|n| n.is_element() && n.tag_name().name() == "response")
    {
        if let Some(item) = parse_response(&response) {
            items.push(item);
        }
    }
    Ok(items)
}

fn parse_response(node: &Node<'_, '_>) -> Option<DavItem> {
    let href = child_text(node, "href")?;
    let href = decode_href(href.trim());
    if href.is_empty() {
        return None;
    }

    let mut is_dir = false;
    let mut size = None;
    let mut modified = None;
    let mut content_type = None;
    let mut etag = None;
    let mut display_name = None;

    // A response may carry several propstat blocks; collect all of them.
    for propstat in node
        .children()
        .filter(|n| n.is_element() && n.tag_name().name() == "propstat")
    {
        let Some(prop) = propstat
            .children()
            .find(|n| n.is_element() && n.tag_name().name() == "prop")
        else {
            continue;
        };

        for element in prop.children().filter(|n| n.is_element()) {
            match element.tag_name().name() {
                "resourcetype" => {
                    is_dir |= element
                        .children()
                        .any(|n| n.is_element() && n.tag_name().name() == "collection");
                }
                "getcontentlength" => {
                    size = element.text().and_then(|t| t.trim().parse::<u64>().ok());
                }
                "getlastmodified" => {
                    modified = element
                        .text()
                        .map(str::trim)
                        .filter(|t| !t.is_empty())
                        .map(str::to_owned);
                }
                "getcontenttype" => {
                    content_type = element
                        .text()
                        .map(str::trim)
                        .filter(|t| !t.is_empty())
                        .map(str::to_owned);
                }
                "getetag" => {
                    etag = element
                        .text()
                        .map(str::trim)
                        .filter(|t| !t.is_empty())
                        .map(str::to_owned);
                }
                "displayname" => {
                    display_name = element
                        .text()
                        .map(str::trim)
                        .filter(|t| !t.is_empty())
                        .map(str::to_owned);
                }
                _ => {}
            }
        }
    }

    let name = display_name.unwrap_or_else(|| file_name(&href).to_owned());
    // The parser stores the raw href; the client converts it to a collection-relative path.
    Some(DavItem {
        path: href,
        name: if name.is_empty() {
            "/".to_owned()
        } else {
            name
        },
        is_dir,
        size,
        modified,
        content_type,
        etag,
    })
}

fn child_text<'a>(node: &Node<'a, '_>, local_name: &str) -> Option<&'a str> {
    node.children()
        .find(|n| n.is_element() && n.tag_name().name() == local_name)
        .and_then(|n| n.text())
}
