use crate::client::{self, Client, Options};
use crate::format;
use crate::memory;
use crate::protocol::{Reply, Request};
use crate::search::Sort;
use serde_json::{Value, json};
use std::io::{BufRead, Write};

const MODERN: &str = "2026-07-28";
const LEGACY: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
const VERSION_KEY: &str = "io.modelcontextprotocol/protocolVersion";
const INSTRUCTIONS: &str = "Trawl searches an index of every file and folder on this Windows PC in \
milliseconds. Prefer it to recursive listing, find or dir /s when you do not already know where something is.";

fn server_info() -> Value {
    json!({"name": "trawl", "version": env!("CARGO_PKG_VERSION")})
}

fn tools() -> Value {
    json!([
        {
            "name": "search",
            "description": "Find files and folders anywhere on this PC, usually in milliseconds. Words are ANDed, | is OR, ! is NOT. Filters: ext:pdf;md type:image size:>10mb dm:last7d in:C:\\dir parent:C:\\dir folder: content:text (also reads Office and PDF documents) regex: dupe: width:>1920 artist:name. Call syntax for the full list. A note in the answer says when a similar spelling was searched instead or the index is incomplete. Pass queries to run several searches at once.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": {"type": "string"},
                    "queries": {"type": "array", "items": {"type": "string"}, "maxItems": 10},
                    "limit": {"type": "integer", "description": "results per query, default 20, max 500"},
                    "offset": {"type": "integer"},
                    "sort": {"enum": ["relevance", "name", "path", "size", "extension", "modified", "created"]},
                    "reverse": {"type": "boolean"}
                }
            },
            "annotations": {"readOnlyHint": true}
        },
        {
            "name": "disk_usage",
            "description": "What takes up space: the biggest subfolders and files of a folder, or of all drives.",
            "inputSchema": {
                "type": "object",
                "properties": {"path": {"type": "string"}, "limit": {"type": "integer", "description": "default 10"}}
            },
            "annotations": {"readOnlyHint": true}
        },
        {
            "name": "syntax",
            "description": "Full query syntax of search, plus index status.",
            "inputSchema": {"type": "object", "properties": {}},
            "annotations": {"readOnlyHint": true}
        },
        {
            "name": "show",
            "description": "Open the Trawl window on the user's screen with a query, so they can see and pick results.",
            "inputSchema": {"type": "object", "properties": {"query": {"type": "string"}}, "required": ["query"]}
        }
    ])
}

fn number(arguments: &Value, key: &str, fallback: usize, max: usize) -> usize {
    arguments[key].as_u64().map(|v| v.min(max as u64) as usize).unwrap_or(fallback)
}

struct Tools {
    client: Option<Client>,
}

impl Tools {
    fn with_client<T>(&mut self, work: impl Fn(&mut Client) -> Result<T, String>) -> Result<T, String> {
        if let Some(client) = &mut self.client {
            match work(client) {
                Err(error) if error.contains("connection lost") => self.client = None,
                other => return other,
            }
        }
        let mut client = Client::connect()?;
        let result = work(&mut client);
        self.client = Some(client);
        result
    }

    fn search(&mut self, arguments: &Value) -> Result<String, String> {
        let sort = match arguments["sort"].as_str() {
            Some(name) => Sort::parse(name).ok_or_else(|| format!("unknown sort '{name}'"))?,
            None => Sort::Relevance,
        };
        let options = Options {
            sort,
            reverse: arguments["reverse"].as_bool().unwrap_or(false),
            offset: number(arguments, "offset", 0, usize::MAX >> 1),
            limit: number(arguments, "limit", 20, 500),
            near: true,
        };
        let mut queries: Vec<&str> = Vec::new();
        queries.extend(arguments["query"].as_str());
        if let Some(list) = arguments["queries"].as_array() {
            queries.extend(list.iter().filter_map(Value::as_str).take(10));
        }
        if queries.is_empty() {
            return Err("pass query (a string) or queries (an array of strings)".into());
        }
        let mut out = String::new();
        let mut failed = 0;
        for query in &queries {
            if queries.len() > 1 {
                out.push_str(&format!("## {query}\n"));
            }
            match self.with_client(|client| client::search(client, query, options)) {
                Ok(results) => out.push_str(&format::results(&results)),
                Err(error) => {
                    failed += 1;
                    out.push_str(&format!("error: {error}\n"));
                }
            }
        }
        if failed == queries.len() { Err(out) } else { Ok(out) }
    }

    fn call(&mut self, name: &str, arguments: &Value) -> Option<Result<String, String>> {
        Some(match name {
            "search" => self.search(arguments),
            "disk_usage" => {
                let request = Request::Du {
                    path: arguments["path"].as_str().filter(|p| !p.is_empty()).map(String::from),
                    limit: number(arguments, "limit", 10, 100),
                };
                self.with_client(|client| match client.call(&request)? {
                    Reply::Usage { usage, note, .. } => Ok(format::usage(&usage, note.as_deref())),
                    _ => Err("unexpected reply".into()),
                })
            }
            "syntax" => {
                let status = self.with_client(|client| match client.call(&Request::Status)? {
                    Reply::Status(status) => Ok(format::status(&status)),
                    _ => Err("unexpected reply".into()),
                });
                Ok(format!("{}\n{}", crate::SPEC, status.unwrap_or_else(|error| error)))
            }
            "show" => {
                let query = arguments["query"].as_str().unwrap_or_default();
                crate::launch_window(query).map(|()| "window opened".to_string())
            }
            _ => return None,
        })
    }

    fn handle(&mut self, message: &Value) -> Option<Value> {
        let id = message.get("id").filter(|id| !id.is_null())?.clone();
        let method = message["method"].as_str()?;
        let params = &message["params"];
        let version = params["_meta"][VERSION_KEY].as_str();
        let error = |code: i64, text: &str, data: Value| {
            let mut error = json!({"code": code, "message": text});
            if !data.is_null() {
                error["data"] = data;
            }
            Some(json!({"jsonrpc": "2.0", "id": id, "error": error}))
        };
        if let Some(requested) = version.filter(|&v| v != MODERN && !LEGACY.contains(&v)) {
            let supported: Vec<&str> = std::iter::once(MODERN).chain(LEGACY).collect();
            return error(-32022, "unsupported protocol version", json!({"supported": supported, "requested": requested}));
        }
        let mut result = match method {
            "initialize" => {
                let asked = params["protocolVersion"].as_str().unwrap_or_default();
                let chosen = LEGACY.iter().find(|&&v| v == asked).copied().unwrap_or(LEGACY[0]);
                json!({
                    "protocolVersion": chosen,
                    "capabilities": {"tools": {}},
                    "serverInfo": server_info(),
                    "instructions": INSTRUCTIONS
                })
            }
            "server/discover" => json!({
                "supportedVersions": std::iter::once(MODERN).chain(LEGACY).collect::<Vec<_>>(),
                "capabilities": {"tools": {}},
                "instructions": INSTRUCTIONS,
                "ttlMs": 3_600_000,
                "cacheScope": "private"
            }),
            "ping" => json!({}),
            "tools/list" => {
                let mut result = json!({"tools": tools()});
                if version == Some(MODERN) {
                    result["ttlMs"] = json!(3_600_000);
                    result["cacheScope"] = json!("private");
                }
                result
            }
            "tools/call" => {
                let name = params["name"].as_str().unwrap_or_default();
                match self.call(name, &params["arguments"]) {
                    Some(outcome) => {
                        let failed = outcome.is_err();
                        let text = outcome.unwrap_or_else(|error| error);
                        json!({"content": [{"type": "text", "text": text}], "isError": failed})
                    }
                    None => return error(-32602, &format!("unknown tool: {name}"), Value::Null),
                }
            }
            _ => return error(-32601, &format!("unknown method: {method}"), Value::Null),
        };
        if version == Some(MODERN) {
            result["resultType"] = json!("complete");
            result["_meta"] = json!({"io.modelcontextprotocol/serverInfo": server_info()});
        }
        Some(json!({"jsonrpc": "2.0", "id": id, "result": result}))
    }
}

pub fn serve(input: impl BufRead, mut output: impl Write) -> std::io::Result<()> {
    memory::turn_on(true);
    let mut tools = Tools { client: None };
    for line in input.lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let reply = match serde_json::from_str::<Value>(&line) {
            Ok(message) => tools.handle(&message),
            Err(_) => Some(json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32700, "message": "parse error"}})),
        };
        if let Some(reply) = reply {
            serde_json::to_writer(&mut output, &reply)?;
            output.write_all(b"\n")?;
            output.flush()?;
        }
    }
    Ok(())
}
