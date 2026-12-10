use anyhow::{Result, ensure};
use laravel_ai::{data::{FinishReason, Meta, TextUsage, ToolCall}, messages::Message, middleware::StepResponse, provider_tools::{WebSearch, WebFetch, FileSearch, CodeExecution}, schema::{JsonSchema, Properties, Type}, Request, Tool, Tools};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::HashSet, ffi::OsString, path::PathBuf, sync::{Arc, atomic::{AtomicBool, Ordering}}, time::Duration};
use tokio::{net::UnixStream, io::{AsyncReadExt, AsyncWriteExt}};

const LIMIT: usize = 16 * 1024 * 1024;

/// A trusted local controller. A new socket is used per request, with no automatic replay.
#[derive(Clone)]
pub struct Bridge { path: PathBuf, fenced: Arc<AtomicBool> }
impl Bridge {
    pub fn new(path: OsString) -> Self { Self { path:path.into(), fenced:Arc::new(AtomicBool::new(false)) } }
    pub fn is_fenced(&self) -> bool { self.fenced.load(Ordering::Acquire) }
    pub fn active(&self) -> laravel::Result<()> {
        if self.is_fenced() { Err(laravel::Error::msg("Controller execution fenced")) } else { Ok(()) }
    }
    pub async fn call(&self, method:&str, params:Value) -> laravel::Result<Value> {
        self.active()?;
        let operation = async {
            let bytes=serde_json::to_vec(&json!({"method":method,"params":params}))?;
            ensure!(bytes.len()<=LIMIT,"request exceeds limit");
            let mut socket=UnixStream::connect(&self.path).await?;
            socket.write_u32(bytes.len() as u32).await?;
            socket.write_all(&bytes).await?;
            let len=socket.read_u32().await? as usize;
            ensure!(len<=LIMIT,"response exceeds limit");
            let mut body=vec![0;len]; socket.read_exact(&mut body).await?;
            let result:Value=serde_json::from_slice(&body)?;
            ensure!(result["ok"]==true && result.get("result").is_some(),"controller rejected request");
            Ok::<Value,anyhow::Error>(result["result"].clone())
        };
        match tokio::time::timeout(Duration::from_secs(900),operation).await {
            Ok(Ok(value))=>Ok(value),
            _=>{self.fenced.store(true,Ordering::Release);Err(laravel::Error::msg("Controller response unavailable; execution fenced"))}
        }
    }
}

#[derive(Clone,Deserialize,Serialize)]
#[serde(deny_unknown_fields)]
pub struct ToolDefinition { pub name:String, pub description:String, pub schema:Value }
fn properties(schema:&Value)->Result<Properties>{
    ensure!(schema["type"]=="object","expected object schema");
    let mut schema=schema.clone();
    if schema["properties"]==json!([]){schema["properties"]=json!({});}
    let t=Type::from_value(&schema).ok_or_else(||anyhow::anyhow!("unsupported schema"))?;
    let converted=t.to_value();
    if let Some(props)=schema.get("properties"){
        ensure!(props==&converted["properties"] || (props==&json!({})&&converted.get("properties").is_none()),"schema conversion lost constraints");
    }
    if let Some(required)=schema.get("required"){ensure!(required==&converted["required"] || required==&json!([]),"schema conversion lost required fields");}
    Ok(t.properties().clone())
}
pub fn validate_catalog(defs:&[ToolDefinition])->Result<()>{
    let mut names=HashSet::new();
    ensure!(defs.len()<=512,"too many tools");
    for d in defs{
        ensure!(!d.name.is_empty()&&d.name.len()<=128&&names.insert(&d.name),"invalid or duplicate tool name");
        properties(&d.schema)?;
    }
    Ok(())
}

pub struct RemoteTool { definition:ToolDefinition, bridge:Bridge, properties:Properties }
impl RemoteTool {
    pub fn new(definition:ToolDefinition,bridge:Bridge)->Self{
        let properties=properties(&definition.schema).expect("validated schema");
        Self{definition,bridge,properties}
    }
}
impl Tool for RemoteTool {
    fn name(&self)->String{self.definition.name.clone()}
    fn description(&self)->String{self.definition.description.clone()}
    fn schema(&self,_:&JsonSchema)->Properties{self.properties.clone()}
    async fn handle(&self,request:Request)->laravel::Result<String>{
        self.bridge.active()?;
        let id=request.tool_call_id().ok_or_else(||laravel::Error::msg("Tool identity required"))?;
        let reply=self.bridge.call("tool",json!({"name":self.definition.name,"call_id":id,"arguments":request.all()})).await?;
        let Some(output)=reply["text"].as_str() else {self.bridge.fenced.store(true,Ordering::Release);return Err(laravel::Error::msg("Invalid controller tool response"));};
        if reply["rejected"]==true{return Err(laravel::Error::msg(output.to_owned()));}
        Ok(output.to_owned())
    }
}

#[derive(Clone,Deserialize,Serialize)]
#[serde(tag="kind",rename_all="snake_case",deny_unknown_fields)]
pub enum NativeTool {
    WebSearch { max:Option<u32>, #[serde(default)] domains:Vec<String> },
    WebFetch { max:Option<u32>, #[serde(default)] domains:Vec<String> },
    FileSearch { stores:Vec<String> },
    CodeExecution,
}
impl NativeTool{
    pub fn add(&self,tools:&mut Tools){
        match self{
            Self::WebSearch{max,domains}=>{let mut t=WebSearch::new().allow(domains.clone());t.max_searches=*max;tools.provider(t);},
            Self::WebFetch{max,domains}=>{let mut t=WebFetch::new().allow(domains.clone());t.max_searches=*max;tools.provider(t);},
            Self::FileSearch{stores}=>{tools.provider(FileSearch::new(stores.clone()));},
            Self::CodeExecution=>{tools.provider(CodeExecution::new());},
        }
    }
}

pub fn message_value(message:&Message)->Value{
    match message{
        Message::User{content,..}=>json!({"role":"user","content":content}),
        Message::Assistant{content,tool_calls,replay_blocks,replay_blocks_provider}=>json!({"role":"assistant","content":content,"tool_calls":tool_calls,"replay_blocks":replay_blocks,"replay_provider":replay_blocks_provider}),
        Message::ToolResult{tool_results}=>json!({"role":"tool_result","tool_results":tool_results}),
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Inference {text:String, tool_calls:Vec<ToolCall>, usage:TextUsage, meta:Meta, #[serde(default)] reasoning:String}
pub fn inference_response(value:Value,allowed:&[String],final_step:bool)->laravel::Result<StepResponse>{
    let v:Inference=serde_json::from_value(value)?;
    let mut ids=HashSet::new();
    if (!v.tool_calls.is_empty()&&(final_step||!v.text.is_empty())) || (v.tool_calls.is_empty()&&v.text.trim().is_empty()) ||
        v.tool_calls.iter().any(|c|!allowed.contains(&c.name)||c.id.is_empty()||!ids.insert(c.id.clone())){
        return Err(laravel::Error::msg("Invalid external inference response"));
    }
    let finish_reason=if v.tool_calls.is_empty(){FinishReason::Stop}else{FinishReason::ToolCalls};
    Ok(StepResponse{text:v.text,tool_calls:v.tool_calls,usage:v.usage,meta:v.meta,reasoning:v.reasoning,finish_reason,..StepResponse::default()})
}
#[cfg(test)]
mod tests{
    use super::*;
    #[test]
    fn rejects_ungranted_batch_before_dispatch(){
        let v=json!({"text":"","tool_calls":[{"id":"a","name":"read","arguments":{}},{"id":"b","name":"write","arguments":{}}],"usage":{"input_tokens":10,"output_tokens":2},"meta":{"provider":"external","model":"test"}});
        assert!(inference_response(v.clone(),&["read".into()],false).is_err());
        assert!(inference_response(v.clone(),&["read".into(),"write".into()],true).is_err());
        assert!(inference_response(v,&["read".into(),"write".into()],false).is_ok());
    }
    #[test]
    fn rejects_unsupported_and_duplicate_tools(){
        let d=ToolDefinition{name:"read".into(),description:"Read".into(),schema:json!({"type":"object","properties":{"path":{"type":"string"}},"required":["path"]})};
        assert!(validate_catalog(&[d.clone()]).is_ok());
        assert!(validate_catalog(&[d.clone(),d]).is_err());
    }
    #[tokio::test]
    async fn unavailable_controller_fences_future_calls(){
        let dir=tempfile::tempdir().unwrap();
        let b=Bridge::new(dir.path().join("missing.sock").into_os_string());
        assert!(b.call("before_step",json!({})).await.is_err());
        assert!(b.is_fenced());
        assert!(b.call("tool",json!({})).await.is_err());
    }
}
