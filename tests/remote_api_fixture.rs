//! Actual SDK inference and tool loop against local synthetic HTTP and Unix
//! socket peers. No provider credentials, live payments, or external network.
use serde_json::{Value,json};
use tokio::{io::{AsyncReadExt,AsyncWriteExt},net::{TcpListener,UnixListener},process::Command};
use std::{path::Path,process::Stdio,time::Duration};

async fn http_request(socket:&mut tokio::net::TcpStream)->Value {
    let mut header=Vec::new();
    while !header.ends_with(b"\r\n\r\n") {
        let mut b=[0];socket.read_exact(&mut b).await.unwrap();header.push(b[0]);assert!(header.len()<16384);
    }
    let headers=String::from_utf8(header).unwrap().to_ascii_lowercase();
    assert!(headers.starts_with("post /v1/chat/completions "));
    let n=headers.lines().find_map(|l|l.strip_prefix("content-length:")).unwrap().trim().parse::<usize>().unwrap();
    assert!(n<1024*1024);
    let mut bytes=vec![0;n];socket.read_exact(&mut bytes).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

async fn run_case(approval:bool) {
    let temp=tempfile::tempdir().unwrap();
    let socket=temp.path().join("tool.sock");
    let listener=UnixListener::bind(&socket).expect("requires filesystem UDS bind on Linux");
    let http=TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url=format!("http://{}/v1/",http.local_addr().unwrap());
    let write=|path:&Path,value:Value|std::fs::write(path,serde_json::to_vec(&value).unwrap()).unwrap();
    let config=temp.path().join("provider.json");
    let job=temp.path().join("job.json");
    let result=temp.path().join("result.json");
    write(&config,json!({"driver":"openai-compatible","url":url,"key":"fixture-only"}));
    write(&job,json!({"provider":"local","model":"fixture-model","instructions":"Use the lookup tool.","input":"Look up item.","timeout":15,
        "max_steps":3,"max_tokens":100,"tools":[{"name":"lookup","description":"Read an item","schema":{"type":"object","properties":{"query":{"type":"string"}},"required":["query"]}}]}));
    let (done,finished)=tokio::sync::oneshot::channel::<()>();
    let provider=tokio::spawn(async move {
        let count=if approval {1}else{2};
        for step in 0..count {
            let (mut stream,_)=http.accept().await.unwrap();
            let body=http_request(&mut stream).await;
            let response=if step==0 {
                assert!(body["tools"].as_array().unwrap().iter().any(|t|t["function"]["name"]=="lookup"));
                json!({"id":"response-1","object":"chat.completion","model":"fixture-model","choices":[{"index":0,"message":{"role":"assistant","content":null,
                    "tool_calls":[{"id":"call-1","type":"function","function":{"name":"lookup","arguments":"{\"query\":\"item\"}"}}]},"finish_reason":"tool_calls"}],
                    "usage":{"prompt_tokens":20,"completion_tokens":5,"total_tokens":25}})
            } else {
                assert!(body["messages"].as_array().unwrap().iter().any(|m|m["role"]=="tool" && m["content"].as_str().is_some_and(|s|s.contains("controller-proof"))));
                json!({"id":"response-2","object":"chat.completion","model":"fixture-model","choices":[{"index":0,"message":{"role":"assistant","content":"verified answer"},"finish_reason":"stop"}],
                    "usage":{"prompt_tokens":30,"completion_tokens":3,"total_tokens":33}})
            };
            let body=response.to_string();
            stream.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).as_bytes()).await.unwrap();
        }
        // Approval must not trigger a second provider call.
        tokio::select! {
            biased;
            _=http.accept()=>panic!("unexpected additional provider invocation"),
            r=finished=>r.unwrap(),
        }
    });
    let broker=tokio::spawn(async move {
        let mut calls=0;
        loop {
            let peer=tokio::time::timeout(Duration::from_secs(2),listener.accept()).await;
            let Ok(Ok((mut stream,_)))=peer else {break;};
            let n=stream.read_u32().await.unwrap() as usize;assert!(n<=1024*1024);
            let mut body=vec![0;n];stream.read_exact(&mut body).await.unwrap();
            let request:Value=serde_json::from_slice(&body).unwrap();
            let response=match request["method"].as_str().unwrap() {
                "before_step"=>json!({}),
                "after_step"=>json!({}),
                "tool"=>{
                    calls+=1;
                    assert_eq!(request["params"]["name"],"lookup");
                    assert_eq!(request["params"]["arguments"]["query"],"item");
                    if approval {json!({"outcome":"approval_required","approval_ref":"review-fixture"})}
                    else {json!({"text":"controller-proof"})}
                },
                other=>panic!("unexpected bridge method {other}"),
            };
            let data=serde_json::to_vec(&json!({"ok":true,"result":response})).unwrap();
            stream.write_u32(data.len() as u32).await.unwrap();stream.write_all(&data).await.unwrap();
            if approval && calls==1 {break;}
        }
        assert_eq!(calls,1);
    });
    let mut cmd=Command::new(env!("CARGO_BIN_EXE_ap-runner"));
    cmd.args(["execute-job","--job"]).arg(&job).arg("--result").arg(&result)
        .env("RUNNER_PROVIDER_CONFIG",&config).env("RUNNER_CONTROLLER_SOCKET",&socket)
        .env_remove("RUNNER_PROVIDER_STDIN").current_dir(temp.path())
        .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).kill_on_drop(true);
    let status=tokio::time::timeout(Duration::from_secs(20),cmd.status()).await.unwrap().unwrap();
    assert!(status.success());
    done.send(()).unwrap();
    let outcome:Value=serde_json::from_slice(&std::fs::read(result).unwrap()).unwrap();
    if approval {
        assert_eq!(outcome["outcome"],"approval_required");
        assert_eq!(outcome["approval_ref"],"review-fixture");
    } else {
        assert_eq!(outcome["outcome"],"completed");
        assert_eq!(outcome["text"],"verified answer");
        assert_eq!(outcome["usage"]["input_tokens"],50);
        assert_eq!(outcome["usage"]["output_tokens"],8);
    }
    provider.await.unwrap();broker.await.unwrap();
}

#[tokio::test]
#[ignore="requires filesystem Unix socket bind; explicitly executed by hosted Rust checks"]
async fn sdk_remote_tool_and_approval_over_real_local_transports() {
    run_case(false).await;
    run_case(true).await;
}

#[tokio::test]
async fn native_responses_request_receives_exact_attachment_bytes() {
    let temp=tempfile::tempdir().unwrap();
    let http=TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url=format!("http://{}/v1/",http.local_addr().unwrap());
    let config=temp.path().join("provider.json");
    let job=temp.path().join("job.json");
    let result=temp.path().join("result.json");
    let manifest=temp.path().join("manifest.json");
    let write=|path:&Path,value:Value|std::fs::write(path,serde_json::to_vec(&value).unwrap()).unwrap();
    write(&config,json!({"driver":"openai","url":url,"key":"fixture-only"}));
    write(&job,json!({"provider":"local","model":"fixture-model","instructions":"Read attachments.","input":"Test input","timeout":15,"max_steps":1}));
    let fixtures=[("a.png","image/png",b"\x89PNG\r\n\x1a\nfixture".as_slice()),("b.pdf","application/pdf",b"%PDF-1.7 fixture".as_slice()),("c.txt","text/plain",b"literal text".as_slice())];
    let manifests=fixtures.iter().map(|(name,mime,bytes)|{
        std::fs::write(temp.path().join(name),bytes).unwrap();
        json!({"path":name,"content_type":mime,"bytes":bytes.len(),"sha256":ring::digest::digest(&ring::digest::SHA256,bytes).as_ref().iter().map(|b|format!("{b:02x}")).collect::<String>()})
    }).collect::<Vec<_>>();
    write(&manifest,json!(manifests));
    let provider=tokio::spawn(async move {
        let (mut socket,_)=http.accept().await.unwrap();
        let mut header=Vec::new();
        while !header.ends_with(b"\r\n\r\n") {
            let mut b=[0];socket.read_exact(&mut b).await.unwrap();header.push(b[0]);assert!(header.len()<16384);
        }
        let headers=String::from_utf8(header).unwrap().to_ascii_lowercase();
        assert!(headers.starts_with("post /v1/responses "));
        let n=headers.lines().find_map(|l|l.strip_prefix("content-length:")).unwrap().trim().parse::<usize>().unwrap();
        assert!(n<1024*1024);
        let mut bytes=vec![0;n];socket.read_exact(&mut bytes).await.unwrap();
        let body:Value=serde_json::from_slice(&bytes).unwrap();
        let parts=body["input"].as_array().unwrap().iter().find(|v|v["role"]=="user").unwrap()["content"].as_array().unwrap();
        assert!(parts.iter().any(|v|v["type"]=="input_image" && v["image_url"]=="data:image/png;base64,iVBORw0KGgpmaXh0dXJl"));
        assert!(parts.iter().any(|v|v["type"]=="input_file" && v["file_data"]=="data:application/pdf;base64,JVBERi0xLjcgZml4dHVyZQ=="));
        assert!(parts.iter().any(|v|v["type"]=="input_text" && v["text"].as_str().is_some_and(|s|s.contains("literal text") && !s.contains("base64"))));
        let body=json!({"status":"completed","output":[{"type":"message","content":[{"type":"output_text","text":"verified answer"}]}],"usage":{}}).to_string();
        socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).as_bytes()).await.unwrap();
    });
    let mut cmd=Command::new(env!("CARGO_BIN_EXE_ap-runner"));
    cmd.args(["execute-job","--job"]).arg(&job).arg("--result").arg(&result)
        .env("RUNNER_PROVIDER_CONFIG",&config).env("RUNNER_ATTACHMENTS",&manifest)
        .env("RUNNER_ATTACHMENT_ROOT",temp.path()).env("RUNNER_ATTACHMENT_DRIVER","openai")
        .env_remove("RUNNER_PROVIDER_STDIN").env_remove("RUNNER_CONTROLLER_SOCKET")
        .current_dir(temp.path()).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).kill_on_drop(true);
    assert!(tokio::time::timeout(Duration::from_secs(20),cmd.status()).await.unwrap().unwrap().success());
    tokio::time::timeout(Duration::from_secs(5),provider).await.unwrap().unwrap();
    let value:Value=serde_json::from_slice(&std::fs::read(result).unwrap()).unwrap();
    assert_eq!(value["outcome"],"completed");
}

/// Actual SDK tool loop: a granted tool result carries only manifest metadata;
/// the next provider request contains exact native media, not text base64.
#[tokio::test]
async fn retrieved_tool_artifacts_are_native_only_on_the_next_provider_step() {
    let temp=tempfile::tempdir().unwrap();
    let socket=temp.path().join("tool.sock");
    let listener=UnixListener::bind(&socket).unwrap();
    let http=TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url=format!("http://{}/v1/",http.local_addr().unwrap());
    let write=|path:&Path,value:Value|std::fs::write(path,serde_json::to_vec(&value).unwrap()).unwrap();
    let config=temp.path().join("provider.json");
    let job=temp.path().join("job.json");
    let result=temp.path().join("result.json");
    let retrieved=temp.path().join("retrieved");
    std::fs::create_dir(&retrieved).unwrap();
    let files=[("image.png","image/png",b"\x89PNG\r\n\x1a\nfixture".as_slice()),("document.pdf","application/pdf",b"%PDF-1.7 fixture".as_slice())];
    let manifests=files.iter().map(|(name,mime,bytes)|{
        std::fs::write(retrieved.join(name),bytes).unwrap();
        json!({"path":name,"content_type":mime,"bytes":bytes.len(),"sha256":ring::digest::digest(&ring::digest::SHA256,bytes).as_ref().iter().map(|b|format!("{b:02x}")).collect::<String>()})
    }).collect::<Vec<_>>();
    write(&config,json!({"driver":"openai","url":url,"key":"fixture-only"}));
    write(&job,json!({"provider":"local","model":"fixture-model","instructions":"Read exact artifact.","input":"Use lookup.","timeout":20,
        "max_steps":3,"max_tokens":100,"tools":[{"name":"lookup","description":"Read an item","schema":{"type":"object","properties":{"query":{"type":"string"}},"required":["query"]}}]}));
    let provider=tokio::spawn(async move {
        for step in 0..3 {
            let (mut socket,_)=http.accept().await.unwrap();
            let mut header=Vec::new();
            while !header.ends_with(b"\r\n\r\n") { let mut b=[0];socket.read_exact(&mut b).await.unwrap();header.push(b[0]);assert!(header.len()<16384); }
            let headers=String::from_utf8(header).unwrap().to_ascii_lowercase();
            assert!(headers.starts_with("post /v1/responses "));
            let n=headers.lines().find_map(|l|l.strip_prefix("content-length:")).unwrap().trim().parse::<usize>().unwrap();
            assert!(n<1024*1024);let mut bytes=vec![0;n];socket.read_exact(&mut bytes).await.unwrap();
            let body:Value=serde_json::from_slice(&bytes).unwrap();
            let input=body["input"].as_array().unwrap();
            let native=input.iter().flat_map(|v|v["content"].as_array().into_iter().flatten()).collect::<Vec<_>>();
            if step==1 {
                assert!(native.iter().any(|v|v["type"]=="input_image" && v["image_url"]=="data:image/png;base64,iVBORw0KGgpmaXh0dXJl"));
                assert!(native.iter().any(|v|v["type"]=="input_file" && v["file_data"]=="data:application/pdf;base64,JVBERi0xLjcgZml4dHVyZQ=="));
                assert!(input.iter().any(|v|v["type"]=="function_call_output" && v["output"].as_str().is_some_and(|s|s=="verified artifact")));
            } else {
                assert!(!native.iter().any(|v|matches!(v["type"].as_str(),Some("input_image"|"input_file"))));
            }
            let response=if step<2 {json!({"status":"completed","output":[{"type":"function_call","id":format!("fc_{step}"),"call_id":format!("call_{step}"),"name":"lookup","arguments":"{\"query\":\"item\"}"}],"usage":{"input_tokens":10,"output_tokens":2}})}
                else {json!({"status":"completed","output":[{"type":"message","content":[{"type":"output_text","text":"verified answer"}]}],"usage":{"input_tokens":10,"output_tokens":3}})};
            let body=response.to_string();
            socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).as_bytes()).await.unwrap();
        }
    });
    let broker=tokio::spawn(async move {
        let mut calls=0;
        loop {
            let Ok(Ok((mut stream,_)))=tokio::time::timeout(Duration::from_secs(2),listener.accept()).await else {break;};
            let n=stream.read_u32().await.unwrap() as usize;assert!(n<=1024*1024);
            let mut bytes=vec![0;n];stream.read_exact(&mut bytes).await.unwrap();
            let request:Value=serde_json::from_slice(&bytes).unwrap();
            let response=match request["method"].as_str().unwrap() {
                "before_step"|"after_step"=>json!({}),
                "tool"=> {
                    calls+=1;
                    if calls==1 {json!({"text":"verified artifact","input_artifacts":manifests})}
                    else {json!({"text":"next text result"})}
                },
                _=>panic!("unexpected bridge method"),
            };
            let bytes=serde_json::to_vec(&json!({"ok":true,"result":response})).unwrap();
            stream.write_u32(bytes.len() as u32).await.unwrap();stream.write_all(&bytes).await.unwrap();
        }
        assert_eq!(calls,2);
    });
    let mut command=Command::new(env!("CARGO_BIN_EXE_ap-runner"));
    command.args(["execute-job","--job"]).arg(&job).arg("--result").arg(&result)
        .env("RUNNER_PROVIDER_CONFIG",&config).env("RUNNER_CONTROLLER_SOCKET",&socket)
        .env("RUNNER_RETRIEVED_ROOT",&retrieved).env("RUNNER_ATTACHMENT_DRIVER","openai")
        .env_remove("RUNNER_PROVIDER_STDIN").env_remove("RUNNER_ATTACHMENTS")
        .current_dir(temp.path()).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).kill_on_drop(true);
    assert!(tokio::time::timeout(Duration::from_secs(25),command.status()).await.unwrap().unwrap().success());
    tokio::time::timeout(Duration::from_secs(5),provider).await.unwrap().unwrap();
    tokio::time::timeout(Duration::from_secs(5),broker).await.unwrap().unwrap();
    let raw=std::fs::read_to_string(result).unwrap();
    assert!(!raw.contains("iVBORw0KGgpmaXh0dXJl") && !raw.contains("JVBERi0xLjcgZml4dHVyZQ=="));
    let outcome:Value=serde_json::from_str(&raw).unwrap();
    assert_eq!(outcome["outcome"],"completed");
    assert_eq!(outcome["usage"]["input_tokens"],30);
}
