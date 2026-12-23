//! A minimal HTTP/1.1 client.
//!
//! iOS is particular about uploads: it expects Apple's header set in Apple's order, with no
//! `Host`. General-purpose clients do not give that much control over the request head.

use crate::{Error, Result, tls};
use std::fmt::Write;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_rustls::{
    TlsConnector, client::TlsStream, rustls::ClientConfig, rustls::pki_types::ServerName,
};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long the other side may accept no data at all before a transfer counts as stalled.
const STALL_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_HEAD: usize = 64 * 1024;
const MAX_BODY: usize = 4 * 1024 * 1024;

pub struct Response {
    pub status: u16,
    pub body: Vec<u8>,
}

pub struct Connection {
    stream: TlsStream<TcpStream>,
}

/// Shared by all outgoing connections, so that they present the same certificate.
#[derive(Clone)]
pub struct Connector(Arc<ClientConfig>);

impl Connector {
    pub fn new() -> Result<Self> {
        tls::client_config().map(Self)
    }

    pub async fn connect(&self, addr: SocketAddr) -> Result<Connection> {
        let handshake = async {
            let tcp = TcpStream::connect(addr).await?;
            tcp.set_nodelay(true)?;
            let name = ServerName::from(addr.ip());
            TlsConnector::from(self.0.clone()).connect(name, tcp).await
        };
        let stream = timeout(CONNECT_TIMEOUT, handshake).await.map_err(|_| Error::TimedOut)??;
        Ok(Connection { stream })
    }
}

impl Connection {
    pub async fn write_head(&mut self, path: &str, headers: &[(&str, &str)]) -> Result<()> {
        let mut head = format!("POST {path} HTTP/1.1\r\n");
        for (name, value) in headers {
            write!(head, "{name}: {value}\r\n").expect("writing to a string");
        }
        head.push_str("\r\n");
        self.write(head.as_bytes()).await
    }

    pub async fn post(
        &mut self,
        path: &str,
        connection: &str,
        body: &[u8],
        wait: Duration,
    ) -> Result<Response> {
        let length = body.len().to_string();
        let headers = [
            ("User-Agent", "AirDrop/1.0"),
            ("Content-Type", "application/octet-stream"),
            ("Connection", connection),
            ("Content-Length", &length),
        ];
        self.write_head(path, &headers).await?;
        self.write(body).await?;
        self.read_response(wait).await
    }

    pub async fn write(&mut self, mut data: &[u8]) -> Result<()> {
        while !data.is_empty() {
            let write = self.stream.write(data);
            let n = timeout(STALL_TIMEOUT, write).await.map_err(|_| Error::TimedOut)??;
            if n == 0 {
                return Err(std::io::Error::from(std::io::ErrorKind::WriteZero).into());
            }
            data = &data[n..];
        }
        let flush = self.stream.flush();
        Ok(timeout(STALL_TIMEOUT, flush).await.map_err(|_| Error::TimedOut)??)
    }

    /// Writes one chunk of a chunked body. An empty chunk ends the body.
    pub async fn write_chunk(&mut self, data: &[u8]) -> Result<()> {
        let mut chunk = format!("{:x}\r\n", data.len()).into_bytes();
        chunk.extend_from_slice(data);
        chunk.extend_from_slice(b"\r\n");
        self.write(&chunk).await
    }

    pub async fn read_response(&mut self, wait: Duration) -> Result<Response> {
        timeout(wait, self.read_response_inner()).await.map_err(|_| Error::TimedOut)?
    }

    async fn read_response_inner(&mut self) -> Result<Response> {
        let mut buf = Vec::new();
        loop {
            if let Some((head_len, status, framing)) = parse_head(&buf)? {
                let mut rest = buf.split_off(head_len);
                if (100..200).contains(&status) {
                    buf = rest;
                    continue;
                }
                let body = match framing {
                    Framing::Length(length) => {
                        while rest.len() < length {
                            self.fill(&mut rest, MAX_BODY).await?;
                        }
                        rest.truncate(length);
                        rest
                    }
                    Framing::Chunked => loop {
                        if let Some(body) = dechunk(&rest)? {
                            break body;
                        }
                        self.fill(&mut rest, MAX_BODY).await?;
                    },
                };
                return Ok(Response { status, body });
            }
            self.fill(&mut buf, MAX_HEAD).await?;
        }
    }

    async fn fill(&mut self, buf: &mut Vec<u8>, limit: usize) -> Result<()> {
        if buf.len() > limit {
            return Err(Error::Protocol("reply is too large".into()));
        }
        match self.stream.read_buf(buf).await? {
            0 => Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof).into()),
            _ => Ok(()),
        }
    }
}

#[derive(Debug, PartialEq)]
enum Framing {
    Length(usize),
    Chunked,
}

/// Returns the length of the head, the status and the body's framing, or `None` if `buf` does
/// not hold the whole head yet.
fn parse_head(buf: &[u8]) -> Result<Option<(usize, u16, Framing)>> {
    let bad = |e: httparse::Error| Error::Protocol(e.to_string());
    let mut headers = [httparse::EMPTY_HEADER; 64];
    let mut response = httparse::Response::new(&mut headers);
    let httparse::Status::Complete(len) = response.parse(buf).map_err(bad)? else {
        return Ok(None);
    };
    let header = |name: &str| {
        let found = response.headers.iter().find(|h| h.name.eq_ignore_ascii_case(name))?;
        std::str::from_utf8(found.value).ok()
    };
    let chunked = header("Transfer-Encoding").is_some_and(|v| v.eq_ignore_ascii_case("chunked"));
    let framing = if chunked {
        Framing::Chunked
    } else {
        // Without a length the reply has no body, as in a bare "406 Not Acceptable".
        let length = header("Content-Length").unwrap_or("0").trim();
        Framing::Length(
            length
                .parse()
                .ok()
                .filter(|n| *n <= MAX_BODY)
                .ok_or_else(|| Error::Protocol("invalid Content-Length".into()))?,
        )
    };
    Ok(Some((len, response.code.unwrap_or(0), framing)))
}

/// Decodes a chunked body, or returns `None` if it is incomplete.
fn dechunk(mut raw: &[u8]) -> Result<Option<Vec<u8>>> {
    let bad = || Error::Protocol("invalid chunked reply".into());
    let mut out = Vec::new();
    loop {
        let (head_len, size) = match httparse::parse_chunk_size(raw).map_err(|_| bad())? {
            httparse::Status::Complete(parsed) => parsed,
            httparse::Status::Partial => return Ok(None),
        };
        raw = &raw[head_len..];
        if size == 0 {
            return Ok(Some(out));
        }
        let size = usize::try_from(size).ok().filter(|n| *n <= MAX_BODY).ok_or_else(bad)?;
        let Some(data) = raw.get(..size + 2) else {
            return Ok(None);
        };
        out.extend_from_slice(&data[..size]);
        raw = &raw[size + 2..];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_replies() {
        assert_eq!(parse_head(b"HTTP/1.1 200 OK\r\nContent-Le").unwrap(), None);
        let head = b"HTTP/1.1 200 OK\r\ncontent-length: 5\r\n\r\nhello";
        assert_eq!(parse_head(head).unwrap(), Some((38, 200, Framing::Length(5))));
        let head = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: Chunked\r\n\r\n";
        assert_eq!(parse_head(head).unwrap().unwrap().2, Framing::Chunked);
        assert!(parse_head(b"HTTP/1.1 200 OK\r\nContent-Length: 99999999999\r\n\r\n").is_err());
        assert!(parse_head(b"SSH-2.0-OpenSSH\r\n\r\n").is_err());
    }

    #[test]
    fn decodes_chunks() {
        assert_eq!(dechunk(b"3\r\nabc\r\n2\r\nde\r\n0\r\n\r\n").unwrap().unwrap(), b"abcde");
        assert_eq!(dechunk(b"3\r\nab").unwrap(), None);
        assert!(dechunk(b"zz\r\n").is_err());
        assert!(dechunk(b"ffffffffffffffff\r\n").is_err());
    }
}
