//! Thin MCP stdio transport inside the managed jail. The native CLI owns its
//! agent loop; this process only forwards granted tools to the trusted parent.
use anyhow::{Result, ensure};
use serde_json::{Value,json};
use std::io::{BufRead, Read, Write};

const SOCKET: &str = "/runner-bridge/control.sock";
const MAX_LINE: usize = 1024*1024;
const PROTOCOL: &str = "2025-11-25";
pub(crate) fn server_config()->Value {
    json!({"mcpServers":{"runner_tools":{"command":"/runner-bin","args":["mcp-stdio"]}}})
}
pub(crate) fn codex_config()->&'static str {
    r#"mcp_servers={runner_tools={command="/runner-bin",args=["mcp-stdio"],required=true,tool_timeout_sec=300}}"#
}

#[derive(Default)]
struct Session {
    negotiated: bool,
    initialized: bool,
}

impl Session {
    async fn handle<F,Fut>(&mut self, request:Value, dispatch:&mut F) -> Option<Value>
    where F:FnMut(&'static str, Value)->Fut, Fut:std::future::Future<Output=Result<Value>> {
        let id=request.get("id");
        let method=request["method"].as_str().unwrap_or("");
        let failure=|code:i64,message:&str|json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}});
        if request["jsonrpc"]!="2.0" || (!id.is_none() && !id.is_some_and(|v|v.is_string()||v.is_i64()||v.is_u64())) {
            return Some(failure(-32600,"Invalid request"));
        }
        if id.is_none() {
            if method=="notifications/initialized" && self.negotiated { self.initialized=true; }
            return None;
        }
        let result=match method {
            "initialize" if !self.negotiated => {
                // Verify the scope-bound parent socket before claiming MCP readiness.
                if !dispatch("catalog_probe",json!({})).await.is_ok_and(|value|value["tools"].is_array()) {
                    return Some(failure(-32000,"Tool catalog unavailable"));
                }
                self.negotiated=true;
                let version=request["params"]["protocolVersion"].as_str().unwrap_or(PROTOCOL);
                let version=if matches!(version,"2024-11-05"|"2025-03-26"|"2025-06-18"|"2025-11-25") {version} else {PROTOCOL};
                json!({"protocolVersion":version,"capabilities":{"tools":{"listChanged":false}},
                    "serverInfo":{"name":"runner-tools","version":env!("CARGO_PKG_VERSION")}})
            }
            "ping"=>json!({}),
            _ if !self.initialized=>return Some(failure(-32002,"MCP session not initialized")),
            "tools/list"=>match dispatch("catalog",json!({})).await {
                Ok(catalog) if catalog["tools"].is_array()=>catalog,
                _=>return Some(failure(-32000,"Tool catalog unavailable")),
            },
            "tools/call"=>{
                let params=&request["params"];
                let Some(name)=params["name"].as_str().filter(|v|native_name(v)) else {
                    return Some(failure(-32602,"Invalid tool name"));
                };
                let args=params.get("arguments").cloned().unwrap_or(json!({}));
                if !args.is_object() { return Some(failure(-32602,"Invalid tool arguments")); }
                // The same RPC id in an attempt is the same call, not a retry.
                let digest=ring::digest::digest(&ring::digest::SHA256, &serde_json::to_vec(id?).ok()?);
                let call_id=format!("mcp-{}",digest.as_ref().iter().map(|b|format!("{b:02x}")).collect::<String>());
                match dispatch("tool",json!({"name":name,"call_id":call_id,"arguments":args})).await {
                    Ok(value) if value["text"].is_string()=>json!({"content":[{"type":"text","text":value["text"]}],
                        "isError":value["rejected"]==true}),
                    _=>json!({"content":[{"type":"text","text":"Controller tool stopped; no retry is authorized."}],"isError":true}),
                }
            }
            _=>return Some(failure(-32601,"Method not found")),
        };
        Some(json!({"jsonrpc":"2.0","id":id,"result":result}))
    }
}

pub(crate) fn native_name(name:&str)->bool {
    !name.is_empty() && name.len()<=128
        && name.bytes().all(|b|b.is_ascii_alphanumeric() || b"_-.".contains(&b))
}

/// Must run as a fixed subcommand with no external destination argument or
/// credential. Input is bounded before JSON parsing; stdout is MCP JSONL only.
pub(crate) fn run()->Result<()> {
    let runtime=tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    let bridge=crate::bridge::Bridge::new(SOCKET.into());
    let mut session=Session::default();
    let mut input=std::io::BufReader::new(std::io::stdin().lock());
    let mut output=std::io::stdout().lock();
    loop {
        let mut line=Vec::new();
        let n=input.by_ref().take((MAX_LINE+1) as u64).read_until(b'\n',&mut line)?;
        if n==0 {break;}
        ensure!(n<=MAX_LINE,"MCP input exceeded bound");
        let request=crate::controller_jobs::parse_unique(std::str::from_utf8(&line)?)?;
        let mut dispatch=|method:&'static str,params:Value| {
            let bridge=bridge.clone();
            async move { bridge.call(method,params).await.map_err(|_|anyhow::anyhow!("controller tool transport stopped")) }
        };
        if let Some(response)=runtime.block_on(session.handle(request,&mut dispatch)) {
            serde_json::to_writer(&mut output,&response)?;
            output.write_all(b"\n")?;
            output.flush()?;
        }
        if bridge.is_fenced(){break;}
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn protocol_exposes_catalog_and_forwards_only_exact_tool_request() {
        let mut s=Session::default();
        let mut dispatch=|method:&'static str, params:serde_json::Value| async move {
            match method {
                "catalog"|"catalog_probe"=>Ok(json!({"tools":[{"name":"inspect","description":"Inspect","inputSchema":{"type":"object"}}]})),
                "tool"=>{assert_eq!(params["name"],"inspect"); assert_eq!(params["arguments"]["id"],"item"); assert!(params["call_id"].as_str().unwrap().starts_with("mcp-")); Ok(json!({"text":"actual result"}))},
                _=>panic!("not a forwarded method")
            }
        };
        assert!(s.handle(json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}),&mut dispatch).await.unwrap()["error"].is_object());
        let init=s.handle(json!({"jsonrpc":"2.0","id":2,"method":"initialize","params":{"protocolVersion":"2025-11-25"}}),&mut dispatch).await.unwrap();
        assert_eq!(init["result"]["protocolVersion"],"2025-11-25");
        assert!(s.handle(json!({"jsonrpc":"2.0","method":"notifications/initialized"}),&mut dispatch).await.is_none());
        let list=s.handle(json!({"jsonrpc":"2.0","id":3,"method":"tools/list"}),&mut dispatch).await.unwrap();
        assert_eq!(list["result"]["tools"][0]["name"],"inspect");
        let result=s.handle(json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"inspect","arguments":{"id":"item"}}}),&mut dispatch).await.unwrap();
        assert_eq!(result["result"]["content"][0]["text"],"actual result");
        let unknown=s.handle(json!({"jsonrpc":"2.0","id":5,"method":"resources/read","params":{"uri":"file:///etc/passwd"}}),&mut dispatch).await.unwrap();
        assert_eq!(unknown["error"]["code"],-32601);
    }
    #[test]
    fn generated_vendor_mcp_configuration_has_one_fixed_local_transport() {
        let c=server_config();
        assert_eq!(c["mcpServers"].as_object().unwrap().len(),1);
        assert_eq!(c["mcpServers"]["runner_tools"]["command"],"/runner-bin");
        assert_eq!(c["mcpServers"]["runner_tools"]["args"],json!(["mcp-stdio"]));
        assert!(c["mcpServers"]["runner_tools"].get("env").is_none());
        assert!(codex_config().contains("required=true"));
        assert!(native_name("read_file"));
        assert!(!native_name("tool*"));
    }

}

#[cfg(test)]
#[tokio::test]
async fn reused_rpc_id_cannot_change_call_identity_when_payload_changes() {
    let mut session=Session{negotiated:true,initialized:true};
    let seen=std::cell::RefCell::new(Vec::<String>::new());
    let mut dispatch=|_:&'static str, params:Value| {
        seen.borrow_mut().push(params["call_id"].as_str().unwrap().to_owned());
        std::future::ready(Ok(json!({"text":"fixture"})))
    };
    for arg in ["first","changed"] {
        session.handle(json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"write","arguments":{"value":arg}}}),&mut dispatch).await.unwrap();
    }
    let ids=seen.borrow();
    assert_eq!(ids.len(),2);
    assert_eq!(ids[0],ids[1],"same RPC id must hit the parent's duplicate fence");
}
