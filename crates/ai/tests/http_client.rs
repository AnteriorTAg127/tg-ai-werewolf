//! 真实 HTTP 传输的集成测试：本地起一个 OpenAI 兼容端点，
//! 验证 Authorization/请求体/响应解析整条链路（不依赖外网与密钥）。

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;

use werewolf_ai::{ChatRequest, OpenAiProvider, Provider};

/// 读完一个 HTTP 请求（行+头+body），返回解码后的 body 文本。
fn read_request(stream: &mut std::net::TcpStream) -> String {
    let mut reader = BufReader::new(stream.try_clone().expect("clone"));
    let mut line = String::new();
    reader.read_line(&mut line).expect("request line");
    let mut content_length = 0usize;
    loop {
        let mut header = String::new();
        reader.read_line(&mut header).expect("header");
        if header == "\r\n" {
            break;
        }
        if let Some(value) = header.to_ascii_lowercase().strip_prefix("content-length:") {
            content_length = value.trim().parse().expect("content-length");
        }
    }
    let mut body = vec![0u8; content_length];
    reader.read_exact(&mut body).expect("body");
    String::from_utf8(body).expect("utf8")
}

#[test]
fn talks_to_openai_compatible_endpoint() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        let mut reader = BufReader::new(stream.try_clone().expect("clone"));
        let mut request_line = String::new();
        reader.read_line(&mut request_line).expect("line");
        assert!(
            request_line.starts_with("POST /v1/chat/completions"),
            "请求行不对：{request_line}"
        );
        let mut headers = String::new();
        let mut content_length = 0usize;
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).expect("header");
            if line == "\r\n" {
                break;
            }
            if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                content_length = value.trim().parse().expect("content-length");
            }
            headers.push_str(&line);
        }
        assert!(
            headers
                .to_ascii_lowercase()
                .contains("authorization: bearer test-key"),
            "缺少鉴权头：{headers}"
        );
        let mut body = vec![0u8; content_length];
        reader.read_exact(&mut body).expect("body");
        let body = String::from_utf8(body).expect("utf8");
        assert!(body.contains(r#""model":"deepseek-test""#), "{body}");
        assert!(body.contains(r#""role":"system""#), "{body}");
        assert!(body.contains("你是狼人杀 NPC"), "{body}");

        let payload = r#"{"choices":[{"message":{"content":"{\"action\":\"skip\"}","reasoning_content":"思考过程"}}],"usage":{"prompt_tokens":11,"completion_tokens":2}}"#;
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            payload.len(),
            payload
        )
        .expect("write");
    });

    let mut provider = OpenAiProvider::new(
        &format!("http://127.0.0.1:{port}/v1"),
        "deepseek-test",
        "test-key",
        5,
    );
    let request = ChatRequest::new("你是狼人杀 NPC", "现在轮到你行动");
    let response = provider.complete(&request).expect("complete");
    assert_eq!(response.text, r#"{"action":"skip"}"#);
    let usage = response.usage.expect("usage");
    assert_eq!(usage.prompt_tokens, 11);
    assert_eq!(usage.completion_tokens, 2);
    server.join().expect("server");
}

#[test]
fn reasoning_only_response_falls_back_to_reasoning() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        read_request(&mut stream);
        let payload =
            r#"{"choices":[{"message":{"content":null,"reasoning_content":"只有思考"}}]}"#;
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            payload.len(),
            payload
        )
        .expect("write");
    });

    let mut provider = OpenAiProvider::new(
        &format!("http://127.0.0.1:{port}/v1"),
        "deepseek-test",
        "test-key",
        5,
    );
    // 推理型模型（DeepSeek-R1 / o1 系）在 token 预算吃紧时只回 reasoning_content，
    // 旧实现直接判「空响应」白丢一次调用；现在回退使用它，让上层有机会抽出答案。
    let resp = provider
        .complete(&ChatRequest::new("sys", "user"))
        .expect("回退到 reasoning_content");
    assert!(
        resp.text.contains("只有思考"),
        "应回退使用推理内容：{:?}",
        resp.text
    );
    server.join().expect("server");
}
