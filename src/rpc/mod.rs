use crate::core::{expand_path, local::LocalBackend, FileMetadata, StorageBackend};
use anyhow::Result;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

const DEFAULT_READ_LIMIT: u64 = 1_048_576;

pub async fn start_server(host: &str, port: u16) -> Result<()> {
    let addr = format!("{}:{}", host, port);
    let listener = TcpListener::bind(&addr).await?;
    log::info!("RPC server listening on {}", addr);
    serve_listener(listener).await
}

async fn serve_listener(listener: TcpListener) -> Result<()> {
    loop {
        let (socket, _) = listener.accept().await?;
        tokio::spawn(async move {
            let (reader, mut writer) = socket.into_split();
            let mut reader = BufReader::new(reader);
            let mut line = String::new();
            loop {
                line.clear();
                let read = match reader.read_line(&mut line).await {
                    Ok(0) => return,
                    Ok(n) => n,
                    Err(_) => return,
                };
                if read == 0 {
                    return;
                }
                if line.trim().is_empty() {
                    continue;
                }

                let response = match serde_json::from_str::<Value>(&line) {
                    Ok(request) => handle_request(request).await,
                    Err(error) => rpc_error(
                        Value::Null,
                        -32700,
                        format!("Parse error: {}", error),
                    ),
                };
                let mut payload = response.to_string();
                payload.push('\n');
                if writer.write_all(payload.as_bytes()).await.is_err() {
                    return;
                }
                if writer.flush().await.is_err() {
                    return;
                }
            }
        });
    }
}

fn rpc_error(id: Value, code: i32, message: impl Into<String>) -> Value {
    json!({
        "jsonrpc": "2.0",
        "error": {"code": code, "message": message.into()},
        "id": id
    })
}

fn required_path(params: &Value) -> std::result::Result<PathBuf, String> {
    let raw = params
        .get("path")
        .and_then(Value::as_str)
        .filter(|path| !path.is_empty())
        .ok_or_else(|| "Missing required param: path".to_string())?;
    Ok(expand_path(Path::new(raw)))
}

fn entry_to_json(entry: &FileMetadata) -> Value {
    json!({
        "path": entry.path.to_string_lossy(),
        "display_name": entry.display_name,
        "size": entry.size,
        "is_dir": entry.is_dir,
        "is_symlink": entry.is_symlink,
        "modified": entry.modified.map(|m| m.to_rfc3339()),
    })
}

async fn handle_request(req: Value) -> Value {
    let id = req.get("id").cloned().unwrap_or(Value::Null);
    let method = req.get("method").and_then(|m| m.as_str()).unwrap_or("");
    let params = req.get("params").cloned().unwrap_or(Value::Null);

    match method {
        "get_version" => json!({
            "jsonrpc": "2.0",
            "result": env!("CARGO_PKG_VERSION"),
            "id": id
        }),
        "ping" => json!({
            "jsonrpc": "2.0",
            "result": "pong",
            "id": id
        }),
        "list_directory" => {
            let path = match required_path(&params) {
                Ok(path) => path,
                Err(message) => return rpc_error(id, -32602, message),
            };
            let backend = LocalBackend;
            match backend.list_directory(&path).await {
                Ok(entries) => {
                    let items: Vec<Value> = entries.iter().map(entry_to_json).collect();
                    json!({
                        "jsonrpc": "2.0",
                        "result": {
                            "path": path.to_string_lossy(),
                            "entries": items
                        },
                        "id": id
                    })
                }
                Err(error) => rpc_error(id, -32000, error.to_string()),
            }
        }
        "get_metadata" => {
            let path = match required_path(&params) {
                Ok(path) => path,
                Err(message) => return rpc_error(id, -32602, message),
            };
            let backend = LocalBackend;
            match backend.get_metadata(&path).await {
                Ok(entry) => json!({
                    "jsonrpc": "2.0",
                    "result": entry_to_json(&entry),
                    "id": id
                }),
                Err(error) => rpc_error(id, -32000, error.to_string()),
            }
        }
        "read_file" => {
            let path = match required_path(&params) {
                Ok(path) => path,
                Err(message) => return rpc_error(id, -32602, message),
            };
            let max_bytes = params
                .get("max_bytes")
                .and_then(Value::as_u64)
                .unwrap_or(DEFAULT_READ_LIMIT);
            let backend = LocalBackend;
            let metadata = match backend.get_metadata(&path).await {
                Ok(metadata) => metadata,
                Err(error) => return rpc_error(id, -32000, error.to_string()),
            };
            if metadata.is_dir {
                return rpc_error(id, -32000, "Path is a directory");
            }
            if metadata.size > max_bytes {
                return rpc_error(
                    id,
                    -32000,
                    format!("File is too large ({} > {} bytes)", metadata.size, max_bytes),
                );
            }
            match backend.read_file(&path).await {
                Ok(data) => match String::from_utf8(data.clone()) {
                    Ok(content) => json!({
                        "jsonrpc": "2.0",
                        "result": {
                            "size": metadata.size,
                            "content": content
                        },
                        "id": id
                    }),
                    Err(_) => rpc_error(id, -32000, "File is not valid UTF-8 text"),
                },
                Err(error) => rpc_error(id, -32000, error.to_string()),
            }
        }
        _ => rpc_error(id, -32601, "Method not found"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn request(method: &str, params: Value) -> Value {
        json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
            "id": 1
        })
    }

    #[tokio::test]
    async fn test_ping_and_version() {
        let res = handle_request(request("ping", Value::Null)).await;
        assert_eq!(res["result"], json!("pong"));
        assert_eq!(res["id"], json!(1));

        let res = handle_request(request("get_version", Value::Null)).await;
        assert_eq!(res["result"], json!(env!("CARGO_PKG_VERSION")));
    }

    #[tokio::test]
    async fn test_list_directory_and_metadata() -> Result<()> {
        let dir = tempdir()?;
        let file_path = dir.path().join("hello.txt");
        std::fs::write(&file_path, "hello rpc")?;

        let res = handle_request(request(
            "list_directory",
            json!({"path": dir.path().to_string_lossy()}),
        ))
        .await;
        let entries = res["result"]["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["path"], json!(file_path.to_string_lossy()));
        assert_eq!(entries[0]["size"], json!(9));
        assert_eq!(entries[0]["is_dir"], json!(false));

        let res = handle_request(request(
            "get_metadata",
            json!({"path": file_path.to_string_lossy()}),
        ))
        .await;
        assert_eq!(res["result"]["size"], json!(9));
        assert_eq!(res["result"]["is_dir"], json!(false));
        Ok(())
    }

    #[tokio::test]
    async fn test_read_file_and_errors() -> Result<()> {
        let dir = tempdir()?;
        let file_path = dir.path().join("hello.txt");
        std::fs::write(&file_path, "hello rpc")?;

        let res = handle_request(request(
            "read_file",
            json!({"path": file_path.to_string_lossy()}),
        ))
        .await;
        assert_eq!(res["result"]["content"], json!("hello rpc"));
        assert_eq!(res["result"]["size"], json!(9));

        let res = handle_request(request("read_file", json!({}))).await;
        assert_eq!(res["error"]["code"], json!(-32602));

        let res = handle_request(request(
            "read_file",
            json!({"path": file_path.to_string_lossy(), "max_bytes": 3}),
        ))
        .await;
        assert_eq!(res["error"]["code"], json!(-32000));

        let res = handle_request(request("unknown_method", Value::Null)).await;
        assert_eq!(res["error"]["code"], json!(-32601));
        Ok(())
    }

    #[tokio::test]
    async fn test_server_line_framed_requests() -> Result<()> {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::TcpStream;

        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let server = tokio::spawn(async move {
            let _ = serve_listener(listener).await;
        });

        let stream = TcpStream::connect(addr).await?;
        let (reader, mut writer) = stream.into_split();
        writer
            .write_all(
                b"{\"jsonrpc\":\"2.0\",\"method\":\"ping\",\"id\":1}\n{\"jsonrpc\":\"2.0\",\"method\":\"get_version\",\"id\":2}\nnot-json\n",
            )
            .await?;
        writer.flush().await?;

        let mut reader = BufReader::new(reader);
        let mut line = String::new();
        reader.read_line(&mut line).await?;
        let first: Value = serde_json::from_str(&line)?;
        assert_eq!(first["result"], json!("pong"));

        line.clear();
        reader.read_line(&mut line).await?;
        let second: Value = serde_json::from_str(&line)?;
        assert_eq!(second["result"], json!(env!("CARGO_PKG_VERSION")));

        line.clear();
        reader.read_line(&mut line).await?;
        let third: Value = serde_json::from_str(&line)?;
        assert_eq!(third["error"]["code"], json!(-32700));
        server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn test_read_binary_file_is_rejected() -> Result<()> {
        let dir = tempdir()?;
        let file_path = dir.path().join("binary.bin");
        std::fs::write(&file_path, [0xff, 0xfe, 0x00])?;
        let res = handle_request(request(
            "read_file",
            json!({"path": file_path.to_string_lossy()}),
        ))
        .await;
        assert_eq!(res["error"]["code"], json!(-32000));
        Ok(())
    }
}
