//! Local HTTP fixtures for streaming provider tests.

use serde_json::Value;

pub(crate) fn read_request(stream: &mut std::net::TcpStream) -> Value {
    use std::io::Read;
    let mut buffer = Vec::new();
    let header_end = loop {
        let mut chunk = [0_u8; 4096];
        let read = stream.read(&mut chunk).unwrap();
        assert!(read > 0);
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(end) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            break end + 4;
        }
    };
    let headers = String::from_utf8_lossy(&buffer[..header_end]).to_ascii_lowercase();
    let length = headers
        .lines()
        .find_map(|line| line.strip_prefix("content-length: "))
        .and_then(|value| value.trim().parse::<usize>().ok())
        .unwrap_or(0);
    while buffer.len() < header_end + length {
        let mut chunk = [0_u8; 4096];
        let read = stream.read(&mut chunk).unwrap();
        assert!(read > 0);
        buffer.extend_from_slice(&chunk[..read]);
    }
    serde_json::from_slice(&buffer[header_end..header_end + length]).unwrap()
}

pub(crate) fn respond_sse(stream: &mut std::net::TcpStream, chunks: &[Value]) {
    use std::io::Write;
    let mut body = String::new();
    for chunk in chunks {
        body.push_str(&format!("data: {chunk}\n\n"));
    }
    body.push_str("data: [DONE]\n\n");
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
}

/// Start a chunked SSE response that can be written incrementally.
pub(crate) fn start_sse(stream: &mut std::net::TcpStream) {
    use std::io::Write;
    stream.set_nodelay(true).unwrap();
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    stream.flush().unwrap();
}

pub(crate) fn send_sse(stream: &mut std::net::TcpStream, chunk: &Value) {
    use std::io::Write;
    let data = format!("data: {chunk}\n\n");
    write!(stream, "{:x}\r\n{data}\r\n", data.len()).unwrap();
    stream.flush().unwrap();
}

pub(crate) fn finish_sse(stream: &mut std::net::TcpStream) {
    use std::io::Write;
    write!(stream, "0\r\n\r\n").unwrap();
    stream.flush().unwrap();
}
