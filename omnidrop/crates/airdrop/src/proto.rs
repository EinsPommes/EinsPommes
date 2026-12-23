//! The property lists exchanged in `/Discover` and `/Ask`.

use crate::{Error, Result};
use plist::{Dictionary, Value};
use std::io::Cursor;
use std::path::Path;

/// How this computer introduces itself.
#[derive(Clone, Debug)]
pub struct Identity {
    /// The name other devices show.
    pub name: String,
    pub model: String,
    /// 12 hex digits, also used as the mDNS instance name. Random, so it cannot be used to
    /// follow this computer from one session to the next.
    pub id: String,
}

impl Identity {
    pub fn new(name: impl Into<String>) -> Self {
        let model = if cfg!(windows) { "Windows" } else { "Linux" };
        let id = rand::random::<[u8; 6]>().iter().map(|b| format!("{b:02x}")).collect();
        Self { name: name.into(), model: model.into(), id }
    }
}

/// A file as announced in `/Ask`.
#[derive(Clone, Debug, PartialEq)]
pub struct FileInfo {
    pub name: String,
    pub is_dir: bool,
    /// Older senders leave this out.
    pub size: Option<u64>,
}

/// The parts of an `/Ask` request a receiver needs.
#[derive(Debug, Default, PartialEq)]
pub struct AskRequest {
    pub sender: String,
    pub files: Vec<FileInfo>,
    pub links: Vec<String>,
}

pub fn encode(dict: Dictionary) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    Value::Dictionary(dict).to_writer_binary(&mut out)?;
    Ok(out)
}

pub fn decode(body: &[u8]) -> Result<Dictionary> {
    Value::from_reader(Cursor::new(body))?
        .into_dictionary()
        .ok_or_else(|| Error::Protocol("expected a dictionary".into()))
}

fn string(dict: &Dictionary, key: &str) -> Option<String> {
    dict.get(key)?.as_string().map(str::to_owned)
}

pub fn discover_response(me: &Identity) -> Result<Vec<u8>> {
    let mut d = Dictionary::new();
    // 100 means that this device is visible to everyone.
    d.insert("StatusCode".into(), 100.into());
    d.insert("ReceiverComputerName".into(), me.name.clone().into());
    d.insert("ReceiverModelName".into(), me.model.clone().into());
    d.insert("ReceiverMediaCapabilities".into(), Value::Data(br#"{"Version":1}"#.to_vec()));
    encode(d)
}

pub fn ask_response(me: &Identity) -> Result<Vec<u8>> {
    let mut d = Dictionary::new();
    d.insert("ReceiverComputerName".into(), me.name.clone().into());
    d.insert("ReceiverModelName".into(), me.model.clone().into());
    encode(d)
}

/// The receiver's name, which it leaves out when it does not want to be visible to us.
pub fn receiver_name(discover_response: &[u8]) -> Result<Option<String>> {
    Ok(string(&decode(discover_response)?, "ReceiverComputerName"))
}

pub fn discover_request() -> Result<Vec<u8>> {
    encode(Dictionary::new())
}

pub fn ask_request(me: &Identity, transfer_id: &str, ask: &AskRequest) -> Result<Vec<u8>> {
    let dict = |key: &str, value: Value| Dictionary::from_iter([(key.to_owned(), value)]);
    let kind = if ask.files.is_empty() { "links" } else { "files" };
    let mut d = Dictionary::new();
    d.insert("SenderComputerName".into(), me.name.clone().into());
    d.insert("SenderModelName".into(), me.model.clone().into());
    d.insert("SenderID".into(), me.id.clone().into());
    d.insert("BundleID".into(), "com.apple.finder".into());
    d.insert("ConvertMediaFormats".into(), false.into());
    // iOS 26 refuses the upload if it was not announced with a matching id.
    d.insert("TransferID".into(), dict("id", transfer_id.into()).into());
    d.insert("TransferType".into(), dict(kind, Dictionary::new().into()).into());
    if ask.files.is_empty() {
        let links = ask.links.iter().map(|l| l.as_str().into()).collect();
        d.insert("Items".into(), Value::Array(links));
    } else {
        let files = ask.files.iter().map(|f| file_entry(f).into()).collect();
        d.insert("Files".into(), Value::Array(files));
    }
    encode(d)
}

fn file_entry(file: &FileInfo) -> Dictionary {
    let mut d = Dictionary::new();
    d.insert("FileName".into(), file.name.clone().into());
    d.insert("FileType".into(), uniform_type(file).into());
    d.insert("FileBomPath".into(), format!("./{}", file.name).into());
    d.insert("FileIsDirectory".into(), file.is_dir.into());
    d.insert("ConvertMediaFormats".into(), false.into());
    if let Some(size) = file.size {
        d.insert("FileSize".into(), size.into());
    }
    d
}

/// Apple's type identifier, which iOS uses to choose the app that opens the file.
fn uniform_type(file: &FileInfo) -> &'static str {
    if file.is_dir {
        return "public.folder";
    }
    let ext = Path::new(&file.name).extension().unwrap_or_default();
    match ext.to_string_lossy().to_ascii_lowercase().as_str() {
        "jpg" | "jpeg" => "public.jpeg",
        "png" => "public.png",
        "heic" => "public.heic",
        "gif" => "com.compuserve.gif",
        "webp" => "org.webmproject.webp",
        "mp4" => "public.mpeg-4",
        "mov" => "com.apple.quicktime-movie",
        "mp3" => "public.mp3",
        "m4a" => "com.apple.m4a-audio",
        "wav" => "com.microsoft.waveform-audio",
        "pdf" => "com.adobe.pdf",
        "txt" => "public.plain-text",
        "html" | "htm" => "public.html",
        "vcf" => "public.vcard",
        "zip" => "public.zip-archive",
        _ => "public.data",
    }
}

pub fn parse_ask(body: &[u8]) -> Result<AskRequest> {
    let d = decode(body)?;
    let list = |key: &str| d.get(key).and_then(Value::as_array).cloned().unwrap_or_default();
    let files = list("Files")
        .iter()
        .filter_map(Value::as_dictionary)
        .map(|f| FileInfo {
            name: string(f, "FileName").unwrap_or_else(|| "Unnamed file".into()),
            is_dir: f.get("FileIsDirectory").is_some_and(|v| {
                v.as_boolean().unwrap_or(false) || v.as_signed_integer() == Some(1)
            }),
            size: f.get("FileSize").and_then(Value::as_unsigned_integer),
        })
        .collect::<Vec<_>>();
    let links =
        list("Items").iter().filter_map(|v| v.as_string().map(str::to_owned)).collect::<Vec<_>>();
    if files.is_empty() && links.is_empty() {
        return Err(Error::Protocol("nothing to receive".into()));
    }
    let sender = string(&d, "SenderComputerName").unwrap_or_else(|| "Unknown device".into());
    Ok(AskRequest { sender, files, links })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ask_round_trip() {
        let me = Identity::new("Büro");
        assert_eq!(me.id.len(), 12);
        let mut ask = AskRequest {
            sender: "Büro".into(),
            files: vec![FileInfo { name: "a.jpg".into(), is_dir: false, size: Some(5) }],
            links: vec![],
        };
        let raw = ask_request(&me, "ID", &ask).unwrap();
        assert_eq!(parse_ask(&raw).unwrap(), ask);
        let raw = decode(&raw).unwrap();
        let id = raw["TransferID"].as_dictionary().unwrap();
        assert_eq!(id["id"].as_string(), Some("ID"));

        ask.files.clear();
        ask.links.push("https://example.com".into());
        let raw = ask_request(&me, "ID", &ask).unwrap();
        assert_eq!(parse_ask(&raw).unwrap(), ask);
    }

    #[test]
    fn rejects_garbage() {
        assert!(parse_ask(b"").is_err());
        assert!(parse_ask(b"bplist00junk").is_err());
        assert!(parse_ask(&discover_request().unwrap()).is_err());
        // Deep nesting must be an error, not a stack overflow.
        let mut deep = b"<plist version=\"1.0\">".to_vec();
        deep.extend(b"<array>".repeat(1_000_000));
        assert!(decode(&deep).is_err());
    }
}
