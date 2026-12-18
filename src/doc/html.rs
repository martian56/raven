//! Static HTML output for `rvpm doc --html`: an index page listing the
//! modules and one page per module, sharing a stylesheet. The pages need no
//! server and no network.

use std::path::{Path, PathBuf};

use super::{io_err, DocError, DocItem, DocModule};

const STYLE: &str = r#":root {
  --bg: #fbfaf7; --fg: #1f2328; --muted: #5d6670; --line: #e3e0d8;
  --code-bg: #f2efe8; --accent: #7a3b9c; --side: #f4f2ec;
}
@media (prefers-color-scheme: dark) {
  :root {
    --bg: #15171a; --fg: #e6e3dd; --muted: #9aa3ad; --line: #2b2f35;
    --code-bg: #1d2024; --accent: #c89be0; --side: #1a1c20;
  }
}
* { box-sizing: border-box; }
body { margin: 0; background: var(--bg); color: var(--fg);
  font: 16px/1.6 system-ui, -apple-system, "Segoe UI", sans-serif; }
a { color: var(--accent); text-decoration: none; }
a:hover { text-decoration: underline; }
.layout { display: flex; min-height: 100vh; }
nav { width: 260px; flex: none; background: var(--side); border-right: 1px solid var(--line);
  padding: 20px 16px; position: sticky; top: 0; height: 100vh; overflow-y: auto; }
nav .title { font-weight: 700; display: block; margin-bottom: 12px; color: var(--fg); }
nav input { width: 100%; padding: 6px 8px; margin-bottom: 12px; border: 1px solid var(--line);
  border-radius: 6px; background: var(--bg); color: var(--fg); font: inherit; font-size: 14px; }
nav ul { list-style: none; margin: 0; padding: 0; font-size: 14px; }
nav li { margin: 2px 0; }
nav li.current > a { font-weight: 700; }
nav ul ul { margin: 4px 0 8px 12px; border-left: 1px solid var(--line); padding-left: 8px; }
main { flex: 1; max-width: 900px; padding: 32px 48px 80px; }
h1 { font-size: 28px; margin: 0 0 8px; }
h2 { font-size: 20px; margin: 40px 0 8px; padding-top: 8px; border-top: 1px solid var(--line); }
h3 { font-size: 16px; margin: 24px 0 6px; }
.kind { color: var(--muted); font-weight: 400; font-size: 14px; margin-right: 6px; }
pre { background: var(--code-bg); padding: 12px 14px; border-radius: 6px; overflow-x: auto;
  font-size: 14px; line-height: 1.5; margin: 8px 0; }
code { font-family: ui-monospace, "Cascadia Code", Consolas, monospace; }
p code, li code { background: var(--code-bg); padding: 1px 4px; border-radius: 4px; font-size: 0.9em; }
.summary { color: var(--muted); }
table { border-collapse: collapse; width: 100%; }
td { padding: 6px 12px 6px 0; border-bottom: 1px solid var(--line); vertical-align: top; }
td.count { color: var(--muted); white-space: nowrap; }
.member { margin-left: 20px; }
@media (max-width: 760px) {
  .layout { display: block; }
  nav { width: auto; height: auto; position: static; }
  main { padding: 24px 20px; }
}
"#;

const FILTER_SCRIPT: &str = r#"<script>
document.getElementById("filter").addEventListener("input", function (e) {
  var q = e.target.value.toLowerCase();
  document.querySelectorAll("nav li[data-name]").forEach(function (li) {
    li.style.display = li.getAttribute("data-name").indexOf(q) >= 0 ? "" : "none";
  });
});
</script>"#;

/// Write the site into `dir` and return the path of its index page.
pub(super) fn write_site(
    dir: &Path,
    title: &str,
    modules: &[DocModule],
) -> Result<PathBuf, DocError> {
    std::fs::create_dir_all(dir).map_err(|e| io_err(dir, e))?;
    let write = |name: &str, text: String| -> Result<PathBuf, DocError> {
        let path = dir.join(name);
        std::fs::write(&path, text).map_err(|e| io_err(&path, e))?;
        Ok(path)
    };
    write("style.css", STYLE.to_string())?;
    for (i, m) in modules.iter().enumerate() {
        write(&page_name(m), module_page(title, modules, i))?;
    }
    write("index.html", index_page(title, modules))
}

fn page_name(m: &DocModule) -> String {
    let slug: String = m
        .title
        .trim_end_matches(".rv")
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    format!("{slug}.html")
}

fn page(title: &str, heading: &str, nav: &str, body: &str) -> String {
    format!(
        "<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n\
         <title>{}</title>\n<link rel=\"stylesheet\" href=\"style.css\">\n</head>\n<body>\n\
         <div class=\"layout\">\n<nav>\n<a class=\"title\" href=\"index.html\">{}</a>\n\
         <input id=\"filter\" type=\"search\" placeholder=\"Filter\" aria-label=\"Filter modules\">\n\
         {nav}</nav>\n<main>\n{body}</main>\n</div>\n{FILTER_SCRIPT}\n</body>\n</html>\n",
        escape(heading),
        escape(title),
    )
}

/// The module list for the sidebar, with the items of module `current`.
fn nav(modules: &[DocModule], current: Option<usize>) -> String {
    let mut s = String::from("<ul>\n");
    for (i, m) in modules.iter().enumerate() {
        let here = current == Some(i);
        s.push_str(&format!(
            "<li data-name=\"{}\"{}><a href=\"{}\">{}</a>",
            escape(&m.title.to_lowercase()),
            if here { " class=\"current\"" } else { "" },
            page_name(m),
            escape(&m.title)
        ));
        if here && !m.items.is_empty() {
            s.push_str("<ul>");
            for it in &m.items {
                s.push_str(&format!(
                    "<li><a href=\"#{}\">{}</a></li>",
                    escape(&it.name),
                    escape(&it.name)
                ));
            }
            s.push_str("</ul>");
        }
        s.push_str("</li>\n");
    }
    s.push_str("</ul>\n");
    s
}

fn index_page(title: &str, modules: &[DocModule]) -> String {
    let mut body = format!("<h1>{}</h1>\n", escape(title));
    if modules.is_empty() {
        body.push_str("<p>No documented items were found.</p>\n");
    } else {
        body.push_str("<table>\n");
        for m in modules {
            let first = m.summary.lines().next().unwrap_or("");
            body.push_str(&format!(
                "<tr><td><a href=\"{}\">{}</a></td><td class=\"summary\">{}</td><td class=\"count\">{} item(s)</td></tr>\n",
                page_name(m),
                escape(&m.title),
                inline(first),
                m.items.len()
            ));
        }
        body.push_str("</table>\n");
    }
    page(title, title, &nav(modules, None), &body)
}

fn module_page(title: &str, modules: &[DocModule], index: usize) -> String {
    let m = &modules[index];
    let mut body = format!("<h1>{}</h1>\n", escape(&m.title));
    if !m.summary.is_empty() {
        body.push_str(&format!(
            "<div class=\"summary\">{}</div>\n",
            doc_html(&m.summary)
        ));
    }
    for it in &m.items {
        body.push_str(&item_html(it, None));
    }
    page(
        &format!("{} - {}", m.title, title),
        &format!("{} - {}", m.title, title),
        &nav(modules, Some(index)),
        &body,
    )
}

fn item_html(it: &DocItem, owner: Option<&str>) -> String {
    let id = match owner {
        Some(o) => format!("{o}.{}", it.name),
        None => it.name.clone(),
    };
    let (open, close) = if owner.is_some() {
        ("<div class=\"member\"><h3", "</h3>")
    } else {
        ("<section><h2", "</h2>")
    };
    let mut s = format!(
        "{open} id=\"{}\"><span class=\"kind\">{}</span>{}{close}\n<pre><code>{}</code></pre>\n",
        escape(&id),
        it.kind,
        escape(&it.name),
        escape(&it.signature)
    );
    if !it.doc.is_empty() {
        s.push_str(&doc_html(&it.doc));
    }
    for mem in &it.members {
        s.push_str(&item_html(mem, Some(&it.name)));
    }
    s.push_str(if owner.is_some() {
        "</div>\n"
    } else {
        "</section>\n"
    });
    s
}

/// A doc comment as HTML: blank lines separate paragraphs, `- ` lines make a
/// list, and backticks mark code.
fn doc_html(doc: &str) -> String {
    fn flush_para(out: &mut String, para: &mut Vec<&str>) {
        if !para.is_empty() {
            out.push_str(&format!("<p>{}</p>\n", inline(&para.join(" "))));
            para.clear();
        }
    }
    fn flush_list(out: &mut String, list: &mut Vec<&str>) {
        if !list.is_empty() {
            out.push_str("<ul>\n");
            for item in list.iter() {
                out.push_str(&format!("<li>{}</li>\n", inline(item)));
            }
            out.push_str("</ul>\n");
            list.clear();
        }
    }
    let mut out = String::new();
    let mut para: Vec<&str> = Vec::new();
    let mut list: Vec<&str> = Vec::new();
    for line in doc.lines() {
        let t = line.trim();
        if t.is_empty() {
            flush_para(&mut out, &mut para);
            flush_list(&mut out, &mut list);
        } else if let Some(item) = t.strip_prefix("- ").or_else(|| t.strip_prefix("* ")) {
            flush_para(&mut out, &mut para);
            list.push(item);
        } else {
            flush_list(&mut out, &mut list);
            para.push(t);
        }
    }
    flush_para(&mut out, &mut para);
    flush_list(&mut out, &mut list);
    out
}

/// Escape `text` and turn `code` spans into `<code>`.
fn inline(text: &str) -> String {
    let mut out = String::new();
    let ticks = text.matches('`').count();
    for (i, part) in text.split('`').enumerate() {
        // An unpaired final backtick stays literal.
        if i % 2 == 1 && i < ticks {
            out.push_str(&format!("<code>{}</code>", escape(part)));
        } else if i % 2 == 1 {
            out.push('`');
            out.push_str(&escape(part));
        } else {
            out.push_str(&escape(part));
        }
    }
    out
}

fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}
