use tokio::net::TcpListener;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use serde_json::{json, Value};
use anyhow::Result;

pub async fn start_server(host: &str, port: u16) -> Result<()> {
    let addr = format!("{}:{}", host, port);
    let listener = TcpListener::bind(&addr).await?;
    log::info!("RPC server listening on {}", addr);

    loop {
        let (mut socket, _) = listener.accept().await?;
        tokio::spawn(async move {
            let mut buffer = [0u8; 4096];
            loop {
                let n = match socket.read(&mut buffer).await {
                    Ok(n) if n == 0 => return,
                    Ok(n) => n,
                    Err(_) => return,
                };

                let req_val: Value = match serde_json::from_slice(&buffer[..n]) {
                    Ok(v) => v,
                    Err(e) => {
                        let res = json!({
                            "jsonrpc": "2.0",
                            "error": {"code": -32700, "message": format!("Parse error: {}", e)},
                            "id": null
                        });
                        let _ = socket.write_all(res.to_string().as_bytes()).await;
                        continue;
                    }
                };

                let res = handle_request(req_val).await;
                let _ = socket.write_all(res.to_string().as_bytes()).await;
            }
        });
    }
}

async fn handle_request(req: Value) -> Value {
    let id = req.get("id").cloned().unwrap_or(Value::Null);
    let method = req.get("method").and_then(|m| m.as_str()).unwrap_or("");

    let result = match method {
        "get_version" => json!("0.1.0"),
        "ping" => json!("pong"),
        _ => {
            return json!({
                "jsonrpc": "2.0",
                "error": {"code": -32601, "message": "Method not found"},
                "id": id
            });
        }
    };

    json!({
        "jsonrpc": "2.0",
        "result": result,
        "id": id
    })
}
