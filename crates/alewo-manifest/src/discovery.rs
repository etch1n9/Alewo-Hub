//! Plain-word tool search that answers with everything needed for the first call.
//!
//! A model searches in its own words, not in the words of a plugin author. Terms
//! are therefore ranked instead of all being required, and common synonyms in
//! English and Indonesian are understood. Results name each argument, because a
//! second lookup costs a round trip and hides limits such as "default 4000".

use std::borrow::Cow;

use serde_json::{json, Map, Value};

use crate::{Manifest, PluginNotes, ServerEntry, ToolEntry};

const PAGE: usize = 10;
/// Best matches that include their arguments. The rest are one line each.
const DETAILED: usize = 4;
const MAX_PLUGINS: usize = 40;
const MAX_NAMES: usize = 300;
const MAX_ARGS: usize = 12;

const STOPWORDS: &[&str] = &[
    "a", "an", "the", "to", "on", "in", "of", "at", "by", "for", "and", "or", "with", "from",
    "into", "my", "me", "i", "is", "are", "be", "this", "that", "it", "its", "how", "can", "do",
    "please", "current", "tool", "tools", "using", "yang", "di", "ke", "dan", "atau", "untuk",
    "dari", "dengan", "pada", "ini", "itu", "saya", "sebuah", "cara",
];

/// Words that describe the same thing. They count less than a literal match.
const SYNONYMS: &[&[&str]] = &[
    &[
        "open", "navigate", "visit", "goto", "load", "buka", "kunjungi",
    ],
    &[
        "page", "web", "website", "webpage", "site", "url", "halaman", "situs", "laman",
    ],
    &[
        "read",
        "get",
        "extract",
        "show",
        "view",
        "scrape",
        "baca",
        "ambil",
        "lihat",
        "tampilkan",
    ],
    &[
        "text", "content", "contents", "markdown", "teks", "isi", "konten",
    ],
    &["click", "press", "tap", "klik", "tekan"],
    &["fill", "type", "input", "enter", "isi", "isikan", "ketik"],
    &["screenshot", "capture", "snapshot", "tangkapan", "gambar"],
    &["search", "find", "query", "lookup", "cari", "temukan"],
    &["link", "href", "tautan"],
    &["list", "daftar", "semua"],
    &["delete", "remove", "clear", "hapus", "bersihkan"],
    &["create", "add", "new", "buat", "tambah", "baru"],
    &[
        "update", "edit", "change", "modify", "set", "rename", "ubah", "ganti",
    ],
    &["send", "post", "submit", "kirim"],
    &["close", "quit", "tutup"],
    &["wait", "tunggu"],
    &["run", "execute", "evaluate", "jalankan"],
    &["javascript", "js", "script", "skrip", "expression"],
    &["login", "signin", "authenticate", "masuk"],
    &["file", "document", "berkas", "dokumen"],
    &["folder", "directory", "direktori"],
    &["form", "formulir"],
    &["scroll", "gulir"],
    &["back", "previous", "kembali"],
    &["price", "quote", "harga"],
    &["order", "trade", "position", "transaksi", "posisi"],
    &["buy", "beli", "long"],
    &["sell", "jual", "short"],
    &["account", "balance", "akun", "saldo"],
    &["history", "riwayat"],
    &["message", "pesan"],
    &["time", "date", "waktu", "tanggal"],
];

struct Term {
    /// Accepted spellings and how much each one counts. The literal comes first.
    words: Vec<(String, f32)>,
}

impl Term {
    fn new(word: &str) -> Self {
        let mut words = vec![(word.to_owned(), 1.0)];
        let mut bases = vec![word];
        for suffix in ["ing", "ed", "es", "s"] {
            if let Some(stem) = word.strip_suffix(suffix).filter(|stem| stem.len() >= 3) {
                words.push((stem.to_owned(), 0.8));
                bases.push(stem);
            }
        }
        for group in SYNONYMS
            .iter()
            .filter(|group| bases.iter().any(|base| group.contains(base)))
        {
            for synonym in *group {
                if !words.iter().any(|(known, _)| known == synonym) {
                    words.push(((*synonym).to_owned(), 0.6));
                }
            }
        }
        Self { words }
    }

    /// How well the term fits one tool. Zero means not at all.
    fn fit(&self, tool: &Candidate<'_>, literal_only: bool) -> f32 {
        let words = if literal_only {
            &self.words[..1]
        } else {
            &self.words[..]
        };
        words
            .iter()
            .map(|(word, weight)| weight * tool.field(word))
            .fold(0.0, f32::max)
    }
}

struct Candidate<'a> {
    server: &'a ServerEntry,
    category: &'a str,
    tool: &'a ToolEntry,
    name: String,
    server_name: String,
    description: String,
}

impl Candidate<'_> {
    fn field(&self, word: &str) -> f32 {
        // Very short words appear inside many others, so they must stand alone.
        let usable =
            |found: Found| found == Found::Word || (found == Found::Part && word.len() > 2);
        let name = find(&self.name, word);
        if name == Found::Word {
            return 5.0;
        }
        if usable(name) {
            return 3.0;
        }
        match find(&self.description, word) {
            Found::Word => 2.0,
            found if usable(found) => 1.0,
            _ if usable(find(&self.server_name, word)) => 1.0,
            _ => 0.0,
        }
    }
}

#[derive(PartialEq, Clone, Copy)]
enum Found {
    No,
    Part,
    Word,
}

fn find(text: &str, word: &str) -> Found {
    let mut found = Found::No;
    for (start, _) in text.match_indices(word) {
        let before = text[..start].chars().next_back();
        let after = text[start + word.len()..].chars().next();
        if !before.is_some_and(char::is_alphanumeric) && !after.is_some_and(char::is_alphanumeric) {
            return Found::Word;
        }
        found = Found::Part;
    }
    found
}

fn clip(text: &str, limit: usize) -> Cow<'_, str> {
    let text = text.trim();
    if text.chars().count() <= limit {
        return Cow::Borrowed(text);
    }
    let end = text
        .char_indices()
        .nth(limit)
        .map_or(text.len(), |(index, _)| index);
    let cut = text[..end]
        .rfind(' ')
        .filter(|space| *space > end / 2)
        .unwrap_or(end);
    Cow::Owned(format!("{}…", text[..cut].trim_end()))
}

/// The tool name as `callTool` expects it.
fn call_name(category: &str, tool: &str) -> String {
    if category == "general" {
        tool.to_owned()
    } else {
        format!("{category}.{tool}")
    }
}

/// A short type such as `"load"|"idle"`, `string[]` or `{id: integer}`.
fn render(schema: &Value, depth: usize) -> String {
    if let Some(options) = schema.get("enum").and_then(Value::as_array) {
        let shown: Vec<_> = options.iter().take(8).map(Value::to_string).collect();
        let more = if options.len() > 8 { "|…" } else { "" };
        return shown.join("|") + more;
    }
    if let Some(value) = schema.get("const") {
        return value.to_string();
    }
    for key in ["anyOf", "oneOf"] {
        if let Some(options) = schema.get(key).and_then(Value::as_array) {
            let mut shown: Vec<String> = Vec::new();
            for option in options.iter().take(6) {
                let text = render(option, depth + 1);
                if !shown.contains(&text) {
                    shown.push(text);
                }
            }
            return shown.join("|");
        }
    }
    let one = |kind: &str| match kind {
        "array" => format!(
            "{}[]",
            schema
                .get("items")
                .map_or("any".into(), |items| render(items, depth + 1))
        ),
        "object" => match schema.get("properties").and_then(Value::as_object) {
            Some(fields) if depth < 3 && !fields.is_empty() => {
                let mut shown: Vec<_> = fields
                    .iter()
                    .take(10)
                    .map(|(name, field)| format!("{name}: {}", render(field, depth + 1)))
                    .collect();
                if fields.len() > 10 {
                    shown.push("…".into());
                }
                format!("{{{}}}", shown.join(", "))
            }
            _ => "object".into(),
        },
        other => other.to_owned(),
    };
    match schema.get("type") {
        Some(Value::String(kind)) => one(kind),
        Some(Value::Array(kinds)) => kinds
            .iter()
            .filter_map(Value::as_str)
            .map(one)
            .collect::<Vec<_>>()
            .join("|"),
        _ if schema.get("properties").is_some() => one("object"),
        _ => "any".into(),
    }
}

fn argument(schema: &Value) -> String {
    let mut text = render(schema, 1);
    match (schema.get("minimum"), schema.get("maximum")) {
        (Some(low), Some(high)) => text += &format!(" {low}..{high}"),
        (Some(low), None) => text += &format!(" >= {low}"),
        (None, Some(high)) => text += &format!(" <= {high}"),
        _ => {}
    }
    if let Some(value) = schema.get("default").filter(|value| !value.is_null()) {
        text += &format!(" = {}", clip(&value.to_string(), 40));
    }
    if let Some(description) = schema.get("description").and_then(Value::as_str) {
        text += &format!(" ({})", clip(description, 90));
    }
    text
}

/// Arguments of a tool, optional ones marked with `?`.
fn arguments(tool: &ToolEntry) -> Option<Value> {
    let schema: Value = serde_json::from_str(tool.input_schema.as_ref()?.get()).ok()?;
    let empty = Map::new();
    let fields = schema
        .get("properties")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let required = |name: &str| {
        schema
            .get("required")
            .and_then(Value::as_array)
            .is_some_and(|names| names.iter().any(|entry| entry == name))
    };
    let mut shown = Map::new();
    // Required arguments come first, so the limit below never hides one of them behind an optional one.
    for wanted in [true, false] {
        for (name, field) in fields.iter().filter(|(name, _)| required(name) == wanted) {
            if shown.len() == MAX_ARGS {
                shown.insert(
                    "…".into(),
                    json!(format!("{} more; query the path", fields.len() - MAX_ARGS)),
                );
                return Some(Value::Object(shown));
            }
            let key = if wanted {
                name.clone()
            } else {
                format!("{name}?")
            };
            shown.insert(key, json!(argument(field)));
        }
    }
    Some(Value::Object(shown))
}

fn describe(found: &Candidate<'_>, notes: Option<&PluginNotes>, detailed: bool) -> Value {
    let name = call_name(found.category, &found.tool.name);
    let mut entry = Map::new();
    entry.insert(
        "path".into(),
        json!(format!("{}/{name}", found.server.name)),
    );
    let length = if detailed { 200 } else { 90 };
    entry.insert(
        "description".into(),
        json!(clip(&found.tool.description, length)),
    );
    if detailed {
        if let Some(arguments) = arguments(found.tool) {
            entry.insert("args".into(), arguments);
        }
        let metadata: Option<Value> = found
            .tool
            .mcp_metadata
            .as_ref()
            .and_then(|raw| serde_json::from_str(raw.get()).ok());
        if let Some(metadata) = metadata {
            if let Some(output) = metadata.get("outputSchema") {
                entry.insert("returns".into(), json!(clip(&render(output, 0), 240)));
            }
            let hint = |key: &str| {
                metadata
                    .get("annotations")
                    .and_then(|notes| notes.get(key)?.as_bool())
            };
            if hint("readOnlyHint") == Some(false) || hint("destructiveHint") == Some(true) {
                entry.insert("action".into(), json!(true));
            }
        }
    }
    if let Some(note) = notes.and_then(|notes| notes.tool(&name)) {
        entry.insert("note".into(), json!(note));
    }
    Value::Object(entry)
}

/// What a plugin is for, or nothing if its author did not say.
fn about<'a>(server: &'a ServerEntry, notes: Option<&'a PluginNotes>) -> Option<Cow<'a, str>> {
    notes
        .and_then(PluginNotes::about)
        .or_else(|| {
            Some(server.description.as_str())
                .filter(|text| !matches!(text.trim(), "" | "MCP server"))
        })
        .map(|text| clip(text, 200))
}

fn plugins(manifest: &Manifest) -> Vec<Value> {
    let listed = manifest.servers.iter().take(MAX_PLUGINS).map(|server| {
        let mut entry = json!({"id": server.name, "tools": server.total_tools()});
        if let Some(about) = about(server, manifest.notes.get(&server.name)) {
            entry["about"] = json!(about);
        }
        entry
    });
    listed.collect()
}

/// What the installed plugins are for, as part of the first message to a client.
///
/// A model that only reads "38 tools" looks for another way to open a web page.
/// The text is sent in every session, so its length is limited however many
/// plugins exist. Plugins beyond the limit are named, then counted.
pub fn introduction(manifest: &Manifest) -> String {
    const LIMIT: usize = 600;
    let mut text = String::new();
    let mut shown = 0;
    for server in &manifest.servers {
        let purpose = about(server, manifest.notes.get(&server.name)).map_or_else(
            || {
                let names = server.categories.iter().flat_map(|(category, entry)| {
                    entry
                        .tools
                        .iter()
                        .map(move |tool| call_name(category, &tool.name))
                });
                let some: Vec<_> = names.take(4).collect();
                clip(&format!("{}…", some.join(", ")), 100).into_owned()
            },
            |about| clip(&about, 100).into_owned(),
        );
        let full = format!("{}: {purpose}", server.name);
        let separator = if shown == 0 { "" } else { "; " };
        let used = text.chars().count() + separator.len();
        let entry = if used + full.chars().count() <= LIMIT {
            full
        } else if used + server.name.len() <= LIMIT + 200 {
            server.name.clone()
        } else {
            break;
        };
        text = text + separator + &entry;
        shown += 1;
    }
    match manifest.servers.len() - shown {
        0 if shown == 0 => "none yet".into(),
        0 => text,
        more => format!("{text}; and {more} more"),
    }
}

/// Accept `server/tool`, and the older `server/category/tool`.
fn exact<'a>(server: &'a ServerEntry, rest: &str) -> Option<(&'a str, &'a ToolEntry)> {
    let found = |category: &str, name: &str| {
        let (key, category) = server.categories.get_key_value(category)?;
        Some((
            key.as_str(),
            category.tools.iter().find(|tool| tool.name == name)?,
        ))
    };
    if let Some((category, name)) = rest.split_once('/') {
        return found(category, name);
    }
    found("general", rest).or_else(|| {
        rest.split_once('.')
            .and_then(|(category, name)| found(category, name))
    })
}

/// Answer one `search` query.
pub fn search(manifest: &Manifest, query: &str) -> Value {
    let query = query.trim();
    let (offset, query) = match query.strip_prefix("@matches ") {
        Some(rest) => {
            let Some((offset, terms)) = rest.split_once(' ') else {
                return json!({"error": "expected @matches OFFSET KEYWORDS"});
            };
            let Ok(offset) = offset.parse::<usize>() else {
                return json!({"error": "invalid match offset"});
            };
            if terms.trim().is_empty() {
                return json!({"error": "keywords required"});
            }
            (offset, terms.trim())
        }
        None => (0, query),
    };
    if query.is_empty() {
        let mut overview = json!({
            "servers": manifest.total_servers(), "tools": manifest.total_tools(), "plugins": plugins(manifest)
        });
        if manifest.servers.len() > MAX_PLUGINS {
            overview["more_plugins"] = json!(manifest.servers.len() - MAX_PLUGINS);
        }
        return overview;
    }

    let (server_part, rest) = query.split_once('/').unwrap_or((query, ""));
    if let Some(server) = manifest
        .servers
        .iter()
        .find(|server| server.name.eq_ignore_ascii_case(server_part))
    {
        let notes = manifest.notes.get(&server.name);
        if rest.is_empty() {
            let mut names = server.categories.iter().flat_map(|(category, entry)| {
                entry
                    .tools
                    .iter()
                    .map(move |tool| call_name(category, &tool.name))
            });
            let shown: Vec<_> = names.by_ref().take(MAX_NAMES).collect();
            let mut listing =
                json!({"plugin": server.name, "total": server.total_tools(), "tools": shown});
            if let Some(about) = about(server, notes) {
                listing["about"] = json!(about);
            }
            if server.total_tools() > MAX_NAMES {
                listing["hint"] = json!("more tools exist; search with words");
            }
            return listing;
        }
        if !rest.contains(char::is_whitespace) {
            let Some((category, tool)) = exact(server, rest) else {
                return json!({"matches": [], "total": 0,
                    "hint": format!("no such tool; query {} to list its tools", server.name)});
            };
            let name = call_name(category, &tool.name);
            let mut entry = json!({"server": server.name, "category": category, "tool": tool,
                "path": format!("{}/{name}", server.name)});
            if let Some(note) = notes.and_then(|notes| notes.tool(&name)) {
                entry["note"] = json!(note);
            }
            return entry;
        }
    }
    keywords(manifest, query, offset)
}

fn keywords(manifest: &Manifest, query: &str, offset: usize) -> Value {
    let lowered = query.to_lowercase();
    let mut words: Vec<&str> = lowered
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect();
    if words.iter().any(|word| !STOPWORDS.contains(word)) {
        words.retain(|word| !STOPWORDS.contains(word));
    }
    let mut seen = std::collections::HashSet::new();
    words.retain(|word| seen.insert(*word));
    let terms: Vec<_> = words.into_iter().map(Term::new).collect();

    let candidates: Vec<_> = manifest
        .servers
        .iter()
        .flat_map(|server| {
            let server_name = server.name.to_lowercase();
            server.categories.iter().flat_map(move |(category, entry)| {
                let server_name = server_name.clone();
                entry.tools.iter().map(move |tool| Candidate {
                    server,
                    category,
                    tool,
                    name: call_name(category, &tool.name).to_lowercase(),
                    server_name: server_name.clone(),
                    description: tool.description.to_lowercase(),
                })
            })
        })
        .collect();

    // One word that exists as written means exactly that. Otherwise related words help.
    let literal = terms.len() == 1 && candidates.iter().any(|tool| terms[0].fit(tool, true) > 0.0);
    let fits: Vec<Vec<f32>> = candidates
        .iter()
        .map(|tool| terms.iter().map(|term| term.fit(tool, literal)).collect())
        .collect();
    // A word found in few tools says more than one found in nearly all of them.
    let rarity: Vec<f32> = (0..terms.len())
        .map(|term| {
            let count = fits.iter().filter(|fit| fit[term] > 0.0).count();
            (1.0 + candidates.len() as f32 / count.max(1) as f32).ln()
        })
        .collect();
    let mut hits: Vec<_> = candidates
        .iter()
        .zip(&fits)
        .filter_map(|(tool, fit)| {
            let matched = fit.iter().filter(|value| **value > 0.0).count();
            let sum: f32 = fit
                .iter()
                .zip(&rarity)
                .map(|(value, weight)| value * weight)
                .sum();
            let coverage = matched as f32 / terms.len().max(1) as f32;
            (matched > 0).then(|| (sum * (0.5 + 0.5 * coverage), tool))
        })
        .collect();
    let best = hits.iter().map(|(score, _)| *score).fold(0.0, f32::max);
    if terms.len() > 1 {
        hits.retain(|(score, _)| *score >= best * 0.35);
    }
    hits.sort_by(|a, b| {
        let names = |hit: &Candidate<'_>| (hit.server.name.clone(), hit.name.clone());
        b.0.total_cmp(&a.0)
            .then_with(|| names(a.1).cmp(&names(b.1)))
    });

    let total = hits.len();
    if total == 0 {
        return json!({"matches": [], "total": 0, "plugins": plugins(manifest),
            "hint": "nothing fits; try other words or query a plugin id to list its tools"});
    }
    let matches: Vec<_> = hits
        .iter()
        .enumerate()
        .skip(offset)
        .take(PAGE)
        .map(|(rank, (_, tool))| {
            describe(
                tool,
                manifest.notes.get(&tool.server.name),
                rank < offset + DETAILED,
            )
        })
        .collect();
    let end = offset.saturating_add(matches.len());
    let mut result = json!({"matches": matches, "total": total});
    if end < total {
        result["next_query"] = json!(format!("@matches {end} {query}"));
    }
    result
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, sync::Arc};

    use super::*;
    use crate::{server_entry_from_tools, ManifestBuilder, McpTool};

    fn tool(name: &str, description: &str, input: Value) -> McpTool {
        McpTool {
            mcp_metadata: None,
            name: name.into(),
            description: Some(description.into()),
            input_schema: Some(input),
        }
    }

    fn sample() -> Manifest {
        let none = || json!({"type": "object"});
        let mut rename = tool(
            "note.rename",
            "Rename one note.",
            json!({"type": "object",
            "properties": {"id": {"type": "integer", "minimum": 1}, "tags": {"type": "array", "items": {"type": "string"}}},
            "required": ["id"]}),
        );
        rename.mcp_metadata = Some(json!({"annotations": {"readOnlyHint": false},
            "outputSchema": {"type": "object", "properties": {"id": {"type": "integer"}}}}));
        ManifestBuilder::new()
            .add_server(server_entry_from_tools("web", "MCP server", vec![
                tool("browser_navigate", "Navigate to a URL and wait for the page to load", json!({"type": "object",
                    "properties": {"waitUntil": {"type": "string", "enum": ["load", "idle"]}, "url": {"type": "string"}},
                    "required": ["url"]})),
                tool("browser_markdown", "Extract the current page as Markdown", json!({"type": "object",
                    "properties": {"max_chars": {"type": "number", "description": "Truncate to this many characters (default 4000)"}}})),
                tool("browser_screenshot", "Return the current page as a PNG image", none()),
                tool("browser_click", "Click an element by selector or ref", none()),
                tool("browser_tab_list", "List every open tab with its URL", none()),
                tool("browser_validate", "Validate the identity of a certificate", none()),
            ]))
            .add_server(server_entry_from_tools("notes", "Keeps short notes.", vec![
                tool("note.list", "List notes.", none()), rename,
            ]))
            .build()
    }

    fn first(query: &str) -> String {
        search(&sample(), query)["matches"][0]["path"]
            .as_str()
            .unwrap_or("nothing")
            .to_owned()
    }

    #[test]
    fn everyday_wording_finds_the_right_tool_first() {
        for (query, expected) in [
            ("open a web page", "web/browser_navigate"),
            ("buka halaman web", "web/browser_navigate"),
            ("take a screenshot", "web/browser_screenshot"),
            ("click button", "web/browser_click"),
            ("get page content", "web/browser_markdown"),
            ("browser_markdown", "web/browser_markdown"),
            ("ubah nama note", "notes/note.rename"),
            ("listing notes", "notes/note.list"),
        ] {
            assert_eq!(first(query), expected, "{query}");
        }
    }

    #[test]
    fn a_match_shows_how_to_call_the_tool() {
        let found = search(&sample(), "markdown");
        assert_eq!(found["total"], 1);
        assert_eq!(
            found["matches"][0]["args"]["max_chars?"],
            "number (Truncate to this many characters (default 4000))"
        );
        let navigate = &search(&sample(), "navigate url")["matches"][0]["args"];
        assert_eq!(
            navigate,
            &json!({"url": "string", "waitUntil?": "\"load\"|\"idle\""})
        );
        assert_eq!(navigate.as_object().unwrap().keys().next().unwrap(), "url");
        let rename = &search(&sample(), "rename")["matches"][0];
        assert_eq!(
            rename["args"],
            json!({"id": "integer >= 1", "tags?": "string[]"})
        );
        assert_eq!(
            (&rename["returns"], &rename["action"]),
            (&json!("{id: integer}"), &json!(true))
        );
    }

    #[test]
    fn plugins_are_listed_and_unknown_words_lead_somewhere() {
        let overview = search(&sample(), "");
        assert_eq!(
            (&overview["servers"], &overview["tools"]),
            (&json!(2), &json!(8))
        );
        // "MCP server" says nothing, so it is left out.
        assert_eq!(overview["plugins"][0], json!({"id": "web", "tools": 6}));
        assert_eq!(overview["plugins"][1]["about"], "Keeps short notes.");
        let nothing = search(&sample(), "zebra");
        assert_eq!(
            (
                &nothing["total"],
                nothing["plugins"].as_array().unwrap().len()
            ),
            (&json!(0), 2)
        );
        assert_eq!(
            search(&sample(), "notes")["tools"],
            json!(["note.list", "note.rename"])
        );
    }

    #[test]
    fn introduction_names_purposes_within_a_fixed_size() {
        assert_eq!(introduction(&Manifest::new()), "none yet");
        assert_eq!(
            introduction(&sample()),
            "web: browser_navigate, browser_markdown, browser_screenshot, browser_click…; notes: Keeps short notes."
        );
        let mut builder = ManifestBuilder::new();
        for number in 0..500 {
            let server = format!("plugin_{number:03}");
            builder = builder.add_server(server_entry_from_tools(
                &server,
                &"does things ".repeat(20),
                vec![],
            ));
        }
        let text = introduction(&builder.build());
        assert!(text.chars().count() <= 830, "{}", text.chars().count());
        assert!(text.starts_with("plugin_000: does things") && text.ends_with(" more"));
    }

    #[test]
    fn exact_paths_return_the_unchanged_schema() {
        for path in ["web/browser_markdown", "web/general/browser_markdown"] {
            assert_eq!(
                search(&sample(), path)["tool"]["input_schema"]["properties"]["max_chars"]["type"],
                "number"
            );
        }
        for path in ["notes/note.rename", "notes/note/rename"] {
            let found = search(&sample(), path);
            assert_eq!(
                (&found["tool"]["name"], &found["path"]),
                (&json!("rename"), &json!("notes/note.rename"))
            );
        }
        assert_eq!(search(&sample(), "web/absent")["total"], 0);
    }

    #[test]
    fn short_words_do_not_match_inside_others() {
        // "id" is part of "validate" and "identity".
        assert_eq!(search(&sample(), "id")["total"], 0);
    }

    #[test]
    fn notes_appear_with_their_tool_only() {
        let mut manifest = sample();
        let notes = PluginNotes {
            about: Some("Controls a browser.".into()),
            tools: BTreeMap::from([(
                "browser_markdown".into(),
                "Set max_chars for long pages.".into(),
            )]),
        };
        manifest.notes = Arc::new(BTreeMap::from([("web".into(), notes)]));
        assert_eq!(
            search(&manifest, "markdown")["matches"][0]["note"],
            "Set max_chars for long pages."
        );
        assert_eq!(
            search(&manifest, "web/browser_markdown")["note"],
            "Set max_chars for long pages."
        );
        assert!(search(&manifest, "screenshot")["matches"][0]
            .get("note")
            .is_none());
        assert_eq!(
            search(&manifest, "")["plugins"][0]["about"],
            "Controls a browser."
        );
    }

    #[test]
    fn every_hit_is_reachable_exactly_once() {
        let tools = (0..25)
            .map(|n| tool(&format!("item_{n:02}"), "An item", json!({})))
            .collect();
        let manifest = ManifestBuilder::new()
            .add_server(server_entry_from_tools("many", "", tools))
            .build();
        let (mut query, mut paths) = ("item".to_owned(), Vec::new());
        loop {
            let page = search(&manifest, &query);
            assert_eq!(page["total"], 25);
            paths.extend(
                page["matches"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|hit| hit["path"].to_string()),
            );
            match page["next_query"].as_str() {
                Some(next) => query = next.to_owned(),
                None => break,
            }
        }
        paths.sort();
        paths.dedup();
        assert_eq!(paths.len(), 25);
    }

    #[test]
    fn odd_schemas_and_text_never_panic() {
        let many: Map<String, Value> = (0..40)
            .map(|n| (format!("p{n}"), json!({"type": ["string", "null"]})))
            .collect();
        let manifest = ManifestBuilder::new()
            .add_server(server_entry_from_tools("odd", "", vec![
                tool("a", &"日本語🌱".repeat(200), json!({"type": "object", "properties": many, "required": ["p39"]})),
                tool("b", "日本", json!({"properties": {"x": {"anyOf": [{"type": "string"}, {"$ref": "#/x"}]}, "y": true, "z": {"enum": []}}})),
                tool("c", "日本", json!([])),
            ]))
            .build();
        let found = search(&manifest, "日本");
        assert_eq!(found["total"], 3);
        let a = found["matches"]
            .as_array()
            .unwrap()
            .iter()
            .find(|hit| hit["path"] == "odd/a")
            .unwrap();
        assert_eq!(a["args"].as_object().unwrap().keys().next().unwrap(), "p39");
        assert_eq!(a["args"]["…"], "28 more; query the path");
        for query in [
            "/",
            "odd/",
            "//",
            "@matches x y",
            "@matches 99 日本",
            "İ",
            "%",
            "🌱",
        ] {
            search(&manifest, query);
        }
    }
}
