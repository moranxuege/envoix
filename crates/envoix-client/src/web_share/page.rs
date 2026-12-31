use std::fmt::Write;

use super::*;

pub(super) const PAGE_SIZE: usize = 64;
const STYLE: &str = include_str!("share.css");
const FILE_ICON: &str = r#"<svg aria-hidden="true" viewBox="0 0 24 24"><path d="M5 4a2 2 0 0 1 2-2h7l5 5v13a2 2 0 0 1-2 2H7a2 2 0 0 1-2-2zM13 2v6h6M9 13h6M9 17h4"/></svg>"#;
const DOWNLOAD: &str = r#"<svg aria-hidden="true" viewBox="0 0 24 24"><path d="M12 3v12m-5-5 5 5 5-5M4 15v4a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2v-4"/></svg>"#;

pub(super) fn listing(
    state: &ShareState,
    query: Option<&str>,
    headers: &HeaderMap,
) -> Response<Body> {
    let pages = state.files.len().div_ceil(PAGE_SIZE);
    let page = match query {
        None => 1,
        Some(raw) => {
            let Some(valid) = raw
                .strip_prefix("page=")
                .and_then(decimal)
                .and_then(|i| usize::try_from(i).ok())
                .filter(|i| (1..=pages).contains(i))
            else {
                return error(StatusCode::NOT_FOUND);
            };
            valid
        }
    };
    let chinese = headers
        .get(header::ACCEPT_LANGUAGE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.to_ascii_lowercase().starts_with("zh"));
    let manifest = state.job.manifest().expect("sealed selection");
    let count = state.files.len();
    let minutes = LINK_LIFETIME.as_secs() / 60;
    let (lang, title, total, download, previous, next, notice) = if chinese {
        (
            "zh-Hans",
            "与你共享的文件",
            format!("{count} 个文件"),
            "下载",
            "上一页",
            "下一页",
            format!(
                "链接自创建起 {minutes} 分钟内有效。文件通过未加密的局域网连接传输，请勿转发链接。"
            ),
        )
    } else {
        (
            "en",
            "Files shared with you",
            if count == 1 {
                "1 file".into()
            } else {
                format!("{count} files")
            },
            "Download",
            "Previous",
            "Next",
            format!(
                "This link works for {minutes} minutes from creation. Downloads use unencrypted HTTP on the local network. Keep the link private."
            ),
        )
    };
    let size = file_size(manifest.totals.total_plaintext_bytes);
    let mut html = format!(
        r#"<!doctype html>
<html lang="{lang}"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<meta name="robots" content="noindex,nofollow"><title>{title} · Envoix</title><style>{STYLE}</style></head>
<body><main><header><strong><svg aria-hidden="true" viewBox="0 0 24 24"><path d="M4 6h15m-5-4 5 4-5 4M20 18H5l5-4m-5 4 5 4"/></svg>Envoix</strong><span>LAN / HTTP</span></header>
<h1>{title}</h1><p>{total} · {size}</p>"#
    );
    if !state.archive_names.is_empty() {
        let label = if chinese {
            "下载全部 (ZIP)"
        } else {
            "Download all as ZIP"
        };
        write!(
            html,
            r#"<a class="archive" href="{}{ARCHIVE_PATH}" download>{DOWNLOAD}{label}</a>"#,
            state.prefix
        )
        .unwrap();
    }
    html.push_str("<ul>");
    let offset = (page - 1) * PAGE_SIZE;
    for &id in state.files.iter().skip(offset).take(PAGE_SIZE) {
        let entry = &manifest.entries[id as usize];
        let name = escape(&entry.component);
        let mut folders = Vec::new();
        let mut parent = entry.parent_entry_id;
        while let Some(folder) = parent {
            let folder = &manifest.entries[folder as usize];
            folders.push(escape(&folder.component));
            parent = folder.parent_entry_id;
        }
        folders.reverse();
        let size = file_size(entry.plaintext_size);
        let path = if folders.is_empty() {
            size
        } else {
            format!("<bdi>{}</bdi> · {size}", folders.join(" / "))
        };
        write!(html, r#"<li><a href="{}/d/{id}" download>{FILE_ICON}<span class="file"><bdi>{name}</bdi><small>{path}</small></span><span class="action"><span>{download}</span>{DOWNLOAD}</span></a></li>"#, state.prefix).unwrap();
    }
    html.push_str("</ul>");
    if pages > 1 {
        html.push_str("<nav>");
        if page > 1 {
            write!(html, r#"<a href="?page={}">← {previous}</a>"#, page - 1).unwrap();
        }
        write!(html, "<span>{page} / {pages}</span>").unwrap();
        if page < pages {
            write!(html, r#"<a href="?page={}">{next} →</a>"#, page + 1).unwrap();
        }
        html.push_str("</nav>");
    }
    write!(html, "<footer>{notice}</footer></main></body></html>").unwrap();
    Response::builder()
        .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
        .header(header::CONTENT_LENGTH, html.len())
        .body(body(html))
        .unwrap()
}

fn file_size(bytes: u64) -> String {
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut size = bytes as f64;
    for unit in ["KiB", "MiB", "GiB", "TiB", "PiB", "EiB"] {
        size /= 1024.;
        if size < 1024. {
            return format!("{size:.1} {unit}");
        }
    }
    format!("{bytes} B")
}

// Names occur only in text nodes. URLs use numeric manifest IDs.
fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}
