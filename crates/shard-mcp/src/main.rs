//! `shard-mcp`: a Model Context Protocol server over stdio for a running ShardStroke. Each tool call is one command
//! on the app's automation connection (Settings > Automation, or start the app with `SHARD_CONTROL=1`); the port
//! and key come from `<config>/control.json` (`SHARD_CONFIG_DIR`, else `%APPDATA%\ShardStroke`).

use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::path::PathBuf;

use serde_json::{json, Value};

const INSTRUCTIONS: &str = "Drives the running ShardStroke app (material graphs of its MATERIAL mode). Start with shard_state and \
shard_node_types; build with shard_batch (ops reference earlier results as \"$k\", the id returned by op k); check a node with \
shard_render_node (a picture plus min / max / mean) and the whole window with shard_screenshot. Parameters take numbers, choice \
names, colours as \"#rrggbb\" or [r,g,b] 0..1, gradients as [{pos, color}], curves as [[x,y],...], pictures as a file path. Some nodes hold a graph (pixel_processor, \
value_processor and fx_map a function, subgraph a graph): shard_enter opens it, every graph tool then works in there, shard_exit \
goes back. Every edit shows in the app at once.";

struct Tool {
    name: &'static str,
    cmd: &'static str,
    desc: &'static str,
    schema: fn() -> Value,
}

fn obj(props: Value, required: &[&str]) -> Value {
    json!({ "type": "object", "properties": props, "required": required })
}

fn none() -> Value {
    obj(json!({}), &[])
}

const TOOLS: &[Tool] = &[
    Tool { name: "shard_state", cmd: "app.state", desc: "Mode, project, graph shown, selection, whether the graph is still evaluating.", schema: none },
    Tool {
        name: "shard_set_mode",
        cmd: "app.set_mode",
        desc: "Switch the app to MATERIAL (node graph) or TEXTURE (painting).",
        schema: || obj(json!({ "mode": { "type": "string", "enum": ["material", "texture"] } }), &["mode"]),
    },
    Tool {
        name: "shard_new_project",
        cmd: "app.new_project",
        desc: "New project from a mesh file (fbx, obj, gltf...), shown in MATERIAL; size = texture size.",
        schema: || obj(json!({ "mesh": { "type": "string" }, "size": { "type": "integer" }, "material": { "type": "boolean" } }), &["mesh"]),
    },
    Tool { name: "shard_save_project", cmd: "app.save_project", desc: "Save the project to `path` (.shard).", schema: || obj(json!({ "path": { "type": "string" } }), &["path"]) },
    Tool {
        name: "shard_preview",
        cmd: "graph.preview",
        desc: "What the 3D Preview shows the material on: mesh (the project's), sphere or plane; optional zoom.",
        schema: || obj(json!({ "shape": { "type": "string", "enum": ["mesh", "sphere", "plane"] }, "zoom": { "type": "number" } }), &["shape"]),
    },
    Tool {
        name: "shard_add_material_layer",
        cmd: "layer.add_material",
        desc: "Put a shelf material (.shardmat) on the active texture set as a layer and switch to TEXTURE.",
        schema: || obj(json!({ "path": { "type": "string" } }), &["path"]),
    },
    Tool { name: "shard_layers", cmd: "app.layers", desc: "The active texture set's layers, whether it is still composing, the status line.", schema: none },
    Tool { name: "shard_screenshot", cmd: "app.screenshot", desc: "Picture of the whole app window as it is now.", schema: none },
    Tool {
        name: "shard_node_types",
        cmd: "graph.node_types",
        desc: "Node kinds: inputs, parameters (type, default, range, choices), category. Those of the graph shown, or of `scope`. Optional category filter.",
        schema: || obj(json!({ "category": { "type": "string" }, "scope": { "type": "string", "enum": ["graph", "function"] } }), &[]),
    },
    Tool { name: "shard_graph_get", cmd: "graph.get", desc: "The graph shown: nodes (all parameter values, inputs and what feeds them, errors), links, frames.", schema: none },
    Tool { name: "shard_graph_list", cmd: "graph.list", desc: "The project's graphs and the linked layer, if any.", schema: none },
    Tool {
        name: "shard_graph_new",
        cmd: "graph.new",
        desc: "New graph of the project, shown in MATERIAL. template: start from a finished material (Bricks, Stone pavement, Wood planks, \
Concrete, Rusted metal, Brushed metal, Woven fabric, Leather). empty: no starter nodes.",
        schema: || obj(json!({ "name": { "type": "string" }, "template": { "type": "string" }, "empty": { "type": "boolean" } }), &[]),
    },
    Tool { name: "shard_graph_show", cmd: "graph.show", desc: "Show the project's graph number `index`.", schema: || obj(json!({ "index": { "type": "integer" } }), &["index"]) },
    Tool {
        name: "shard_graph_settings",
        cmd: "graph.settings",
        desc: "Rename the graph, set its output size (256..4096) or seed.",
        schema: || obj(json!({ "name": { "type": "string" }, "size": { "type": "integer" }, "seed": { "type": "integer" } }), &[]),
    },
    Tool {
        name: "shard_add_node",
        cmd: "graph.add_node",
        desc: "Add a node of `kind` at (x, y) with optional parameters and name. Returns its id and inputs, and whether it opens (shard_enter).",
        schema: || obj(json!({ "kind": { "type": "string" }, "name": { "type": "string" }, "x": { "type": "number" }, "y": { "type": "number" }, "params": { "type": "object" } }), &["kind"]),
    },
    Tool {
        name: "shard_enter",
        cmd: "graph.enter",
        desc: "Open the function or subgraph inside node `id`; returns the graph in there.",
        schema: || obj(json!({ "id": { "type": "integer" } }), &["id"]),
    },
    Tool {
        name: "shard_exit",
        cmd: "graph.exit",
        desc: "Back to the graph around the one shown (all: to the outermost).",
        schema: || obj(json!({ "all": { "type": "boolean" } }), &[]),
    },
    Tool {
        name: "shard_group",
        cmd: "graph.group",
        desc: "Put nodes in a new subgraph node; the links in and out stay.",
        schema: || obj(json!({ "ids": { "type": "array", "items": { "type": "integer" } }, "name": { "type": "string" } }), &["ids"]),
    },
    Tool {
        name: "shard_expose",
        cmd: "graph.expose",
        desc: "Expose parameter `param` of node `id`: inside a node, it becomes a parameter of that node (\"<id>.<param>\"); in the outermost graph, of the layer. on: false takes it back.",
        schema: || obj(json!({ "id": { "type": "integer" }, "param": { "type": "string" }, "on": { "type": "boolean" } }), &["id", "param"]),
    },
    Tool {
        name: "shard_pin",
        cmd: "graph.pin",
        desc: "Give node `id` an input that drives parameter `param` (the average of the picture linked). on: false removes it.",
        schema: || obj(json!({ "id": { "type": "integer" }, "param": { "type": "string" }, "on": { "type": "boolean" } }), &["id", "param"]),
    },
    Tool {
        name: "shard_set_params",
        cmd: "graph.set_params",
        desc: "Set parameters of node `id` ({name: value}; \"disabled\": true passes the first input through).",
        schema: || obj(json!({ "id": { "type": "integer" }, "params": { "type": "object" } }), &["id", "params"]),
    },
    Tool {
        name: "shard_reset_params",
        cmd: "graph.reset_params",
        desc: "Back to the defaults (all parameters, or the listed ones) of node `id`.",
        schema: || obj(json!({ "id": { "type": "integer" }, "params": { "type": "array", "items": { "type": "string" } } }), &["id"]),
    },
    Tool {
        name: "shard_connect",
        cmd: "graph.connect",
        desc: "Link the output of `from` into input `input` (index or name, default 0) of `to`.",
        schema: || obj(json!({ "from": { "type": "integer" }, "to": { "type": "integer" }, "input": {} }), &["from", "to"]),
    },
    Tool {
        name: "shard_disconnect",
        cmd: "graph.disconnect",
        desc: "Remove the link into input `input` of `to`.",
        schema: || obj(json!({ "to": { "type": "integer" }, "input": {} }), &["to"]),
    },
    Tool {
        name: "shard_delete",
        cmd: "graph.delete",
        desc: "Delete nodes; keep_links reconnects what fed each one to what it fed.",
        schema: || obj(json!({ "ids": { "type": "array", "items": { "type": "integer" } }, "keep_links": { "type": "boolean" } }), &["ids"]),
    },
    Tool {
        name: "shard_move",
        cmd: "graph.move",
        desc: "Move node `id` to (x, y), graph units.",
        schema: || obj(json!({ "id": { "type": "integer" }, "x": { "type": "number" }, "y": { "type": "number" } }), &["id"]),
    },
    Tool { name: "shard_arrange", cmd: "graph.arrange", desc: "Lay the nodes out in columns by depth (sources left, outputs right) and fit the view.", schema: none },
    Tool {
        name: "shard_select",
        cmd: "graph.select",
        desc: "Select nodes (the last one's properties show).",
        schema: || obj(json!({ "ids": { "type": "array", "items": { "type": "integer" } } }), &["ids"]),
    },
    Tool { name: "shard_view", cmd: "graph.view", desc: "Show node `id` in the 2D View (no id: back to the selection).", schema: || obj(json!({ "id": { "type": "integer" } }), &[]) },
    Tool { name: "shard_fit", cmd: "graph.fit", desc: "Fit the graph view on the selection (or everything).", schema: none },
    Tool {
        name: "shard_frame",
        cmd: "graph.frame",
        desc: "A titled frame around nodes, optional colour.",
        schema: || obj(json!({ "ids": { "type": "array", "items": { "type": "integer" } }, "title": { "type": "string" }, "color": {} }), &["ids"]),
    },
    Tool {
        name: "shard_render_node",
        cmd: "graph.render_node",
        desc: "Picture of node `id`'s output (default 512 px) with its min, max and mean value and the time it took.",
        schema: || obj(json!({ "id": { "type": "integer" }, "size": { "type": "integer" } }), &["id"]),
    },
    Tool { name: "shard_undo", cmd: "graph.undo", desc: "Undo the last graph edit.", schema: none },
    Tool { name: "shard_redo", cmd: "graph.redo", desc: "Redo.", schema: none },
    Tool {
        name: "shard_save_material",
        cmd: "graph.save_material",
        desc: "Save the graph shown to the shelf as a material (.shardmat) named `name`.",
        schema: || obj(json!({ "name": { "type": "string" } }), &[]),
    },
    Tool {
        name: "shard_batch",
        cmd: "graph.batch",
        desc: "Several commands in one go: ops = [{cmd, args}] with cmd one of graph.add_node, graph.connect, graph.set_params, graph.new, \
graph.delete, graph.move, graph.frame, graph.arrange, graph.settings... An argument \"$k\" is the id op k returned (\"$k.field\" another field).",
        schema: || obj(json!({ "ops": { "type": "array", "items": { "type": "object" } } }), &["ops"]),
    },
];

fn config_dir() -> Option<PathBuf> {
    if let Some(d) = std::env::var_os("SHARD_CONFIG_DIR") {
        return Some(PathBuf::from(d));
    }
    Some(PathBuf::from(std::env::var_os("APPDATA")?).join("ShardStroke"))
}

struct Link {
    stream: TcpStream,
    reader: BufReader<TcpStream>,
    token: String,
    next: u64,
}

impl Link {
    fn open() -> Result<Link, String> {
        let path = config_dir().ok_or("no config folder")?.join("control.json");
        let info: Value = std::fs::read_to_string(&path)
            .map_err(|_| format!("ShardStroke's automation is not on ({} is missing): turn on Settings > Automation and restart it, or start it with SHARD_CONTROL=1", path.display()))
            .and_then(|s| serde_json::from_str(&s).map_err(|e| e.to_string()))?;
        let port = info["port"].as_u64().ok_or("control.json has no port")? as u16;
        let stream = TcpStream::connect(("127.0.0.1", port)).map_err(|e| format!("ShardStroke is not answering on port {port} ({e}): is it running with automation on?"))?;
        let reader = BufReader::new(stream.try_clone().map_err(|e| e.to_string())?);
        Ok(Link { stream, reader, token: info["token"].as_str().unwrap_or("").to_string(), next: 1 })
    }

    fn call(&mut self, cmd: &str, args: &Value) -> Result<Value, String> {
        self.next += 1;
        let msg = json!({ "token": self.token, "id": self.next, "cmd": cmd, "args": args });
        writeln!(self.stream, "{msg}").map_err(|e| e.to_string())?;
        let mut line = String::new();
        self.reader.read_line(&mut line).map_err(|e| e.to_string())?;
        if line.is_empty() {
            return Err("the connection closed".into());
        }
        let v: Value = serde_json::from_str(&line).map_err(|e| e.to_string())?;
        if v["ok"].as_bool() == Some(true) {
            Ok(v["result"].clone())
        } else {
            Err(v["error"].as_str().unwrap_or("error").to_string())
        }
    }
}

fn call(link: &mut Option<Link>, cmd: &str, args: &Value) -> Result<Value, String> {
    if link.is_none() {
        *link = Some(Link::open()?);
    }
    match link.as_mut().map(|l| l.call(cmd, args)) {
        Some(Err(_)) => {
            // the app restarted: connect again once
            *link = Some(Link::open()?);
            link.as_mut().ok_or("no link")?.call(cmd, args)
        }
        Some(r) => r,
        None => Err("no link".into()),
    }
}

/// MCP content of a command's result: pictures as image content, the rest as JSON text.
fn content(mut v: Value) -> Value {
    let mut items = Vec::new();
    if let Some(png) = v.get("png_base64").and_then(Value::as_str).map(str::to_string) {
        items.push(json!({ "type": "image", "data": png, "mimeType": "image/png" }));
        if let Some(o) = v.as_object_mut() {
            o.remove("png_base64");
        }
    }
    items.insert(0, json!({ "type": "text", "text": v.to_string() }));
    json!({ "content": items })
}

fn handle(msg: &Value, link: &mut Option<Link>) -> Option<Value> {
    let id = msg.get("id")?.clone();
    let method = msg["method"].as_str().unwrap_or("");
    let result = match method {
        "initialize" => Ok(json!({
            "protocolVersion": msg["params"]["protocolVersion"].as_str().unwrap_or("2025-06-18"),
            "capabilities": { "tools": {} },
            "serverInfo": { "name": "shardstroke", "version": env!("CARGO_PKG_VERSION") },
            "instructions": INSTRUCTIONS,
        })),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": TOOLS.iter().map(|t| json!({ "name": t.name, "description": t.desc, "inputSchema": (t.schema)() })).collect::<Vec<_>>() })),
        "tools/call" => {
            let name = msg["params"]["name"].as_str().unwrap_or("");
            let args = msg["params"].get("arguments").cloned().unwrap_or(json!({}));
            match TOOLS.iter().find(|t| t.name == name) {
                Some(t) => Ok(match call(link, t.cmd, &args) {
                    Ok(v) => content(v),
                    Err(e) => json!({ "content": [{ "type": "text", "text": e }], "isError": true }),
                }),
                None => Err((-32602, format!("unknown tool {name}"))),
            }
        }
        _ => Err((-32601, format!("method not found: {method}"))),
    };
    Some(match result {
        Ok(r) => json!({ "jsonrpc": "2.0", "id": id, "result": r }),
        Err((code, m)) => json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": m } }),
    })
}

fn main() {
    let stdin = std::io::stdin();
    let mut out = std::io::stdout();
    let mut link = None;
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let msg: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(e) => {
                let _ = writeln!(out, "{}", json!({ "jsonrpc": "2.0", "id": null, "error": { "code": -32700, "message": e.to_string() } }));
                continue;
            }
        };
        // notifications (no id) need no answer
        if let Some(answer) = handle(&msg, &mut link) {
            let _ = writeln!(out, "{answer}");
            let _ = out.flush();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protocol_basics() {
        let mut link = None;
        let init = handle(&json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocolVersion": "2025-06-18" } }), &mut link).unwrap();
        assert_eq!(init["result"]["serverInfo"]["name"], "shardstroke");
        assert!(handle(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }), &mut link).is_none());
        let list = handle(&json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }), &mut link).unwrap();
        let tools = list["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), TOOLS.len());
        assert!(tools.iter().all(|t| t["inputSchema"]["type"] == "object"));
        let pic = content(json!({ "png_base64": "iVBOR", "width": 2 }));
        assert_eq!(pic["content"][1]["type"], "image");
        assert!(!pic["content"][0]["text"].as_str().unwrap().contains("iVBOR"));
    }
}
