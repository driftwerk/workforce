//! Files in and out of FreeAgent without their bytes passing through the
//! model: a document's PDF is delivered to the conversation as a download,
//! and a file to attach is named by the artifact it already is.

use base64::Engine as _;
use eyre::{eyre, Result};
use serde_json::{json, Map, Value};

use workforce_agent::artifacts::{
    download_filename, download_marker, global_store, ArtifactBody, ArtifactDescriptor, ContentType,
};
use workforce_agent::runner::CURRENT_AGENT_ID;
use workforce_agent::tools::image_gen::GENERATED_IMAGES_KEY;

use super::spec::{handler, item_id, object, require_str, Resource, ToolSpec};
use crate::adapters::utils::{resolve_staged_file, sniff_mime};

/// The largest file FreeAgent takes as an attachment.
pub(super) const ATTACHMENT_MAX_BYTES: usize = 5 * 1024 * 1024;

const PDF_MIME: &str = "application/pdf";

fn current_agent() -> Result<String> {
    CURRENT_AGENT_ID
        .try_with(Clone::clone)
        .ok()
        .filter(|id| !id.is_empty())
        .ok_or_else(|| eyre!("no agent context for this call; cannot handle the file"))
}

fn decode(data: &str, what: &str) -> Result<Vec<u8>> {
    base64::engine::general_purpose::STANDARD
        .decode(data.split_whitespace().collect::<String>())
        .map_err(|e| eyre!("{what} is not valid base64: {e}"))
}

/// A `resource`'s PDF (`GET /{collection}/:id/pdf`), delivered to the
/// conversation as a downloadable file.
pub(super) fn pdf(name: &'static str, description: &'static str, resource: Resource) -> ToolSpec {
    ToolSpec::read(
        name,
        description,
        object(
            Map::from_iter([("id".to_string(), resource.id_prop())]),
            &["id"],
        ),
        handler(move |c, input| async move {
            let id = item_id(&input, "id")?;
            let agent_id = current_agent()?;
            let answer = c
                .get(&format!("{}/pdf", resource.item_path(&id)), &[])
                .await?;
            let content = answer["pdf"]["content"]
                .as_str()
                .ok_or_else(|| eyre!("FreeAgent answered without the PDF's content"))?;
            let bytes = decode(content, "The PDF FreeAgent returned")?;
            let file_name = download_filename(&format!("{}-{id}", resource.singular), "pdf");
            deliver(&agent_id, name, bytes, &file_name)
        }),
    )
}

fn deliver(agent_id: &str, producer: &str, bytes: Vec<u8>, file_name: &str) -> Result<Value> {
    let store = global_store()
        .ok_or_else(|| eyre!("artifact store is not configured; cannot deliver the PDF"))?;
    let size = bytes.len() as u64;
    let descriptor = ArtifactDescriptor {
        media_type: Some(PDF_MIME.to_string()),
        filename: Some(file_name.to_string()),
        ..ArtifactDescriptor::from_context(producer, ContentType::OctetStream, agent_id.to_string())
    };
    let handle = store
        .write(agent_id, descriptor, ArtifactBody::Bytes(bytes))
        .map_err(|e| eyre!("failed to stage the PDF for delivery: {e}"))?;
    Ok(json!({
        GENERATED_IMAGES_KEY: [download_marker(&handle.id, PDF_MIME, file_name, size)],
        "artifact_id": handle.id.as_str(),
        "filename": file_name,
        "bytes": size,
        "note": "The PDF is being delivered to this conversation as a download, outside your \
                 context: you will not see its contents, and that is expected. Tell the user it \
                 is ready; pass `artifact_id` to a tool that sends or attaches files to reuse it.",
    }))
}

/// The input schema of one file to attach.
pub(super) fn attachment_schema() -> Value {
    json!({
        "type": "object",
        "description": "One file (at most 5 MB), named by `artifact_id` (a file in this \
                        conversation: an upload, a download, a generated PDF) or given as \
                        `data_base64`.",
        "properties": {
            "artifact_id": { "type": "string", "description": "The file's artifact id" },
            "data_base64": { "type": "string", "description": "The file's bytes, base64" },
            "file_name": { "type": "string", "description": "Its name, e.g. receipt.pdf (required with data_base64)" },
            "content_type": { "type": "string", "description": "Its media type, e.g. application/pdf or image/png (read from the artifact when omitted)" },
            "description": { "type": "string", "description": "What it is" },
        },
    })
}

/// A file a call names, read into memory.
pub(super) struct FileInput {
    pub bytes: Vec<u8>,
    pub file_name: String,
    pub content_type: String,
    pub description: Option<String>,
}

/// The file `spec` names by `artifact_id` or carries as `data_base64`, held
/// to FreeAgent's size limit.
pub(super) fn file_input(spec: &Value) -> Result<FileInput> {
    let given = |key: &str| {
        spec[key]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let (bytes, file_name, content_type) = match (given("artifact_id"), given("data_base64")) {
        (Some(id), None) => {
            let staged = resolve_staged_file(&current_agent()?, &id)?;
            (staged.bytes, staged.filename, staged.mime)
        }
        (None, Some(data)) => {
            let bytes = decode(&data, "data_base64")?;
            let file_name = require_str(spec, "file_name")
                .map_err(|_| eyre!("'file_name' is required with data_base64"))?
                .to_string();
            let mime = sniff_mime(&bytes)
                .unwrap_or(ContentType::OctetStream.as_str())
                .to_string();
            (bytes, file_name, mime)
        }
        _ => return Err(eyre!("give exactly one of 'artifact_id' or 'data_base64'")),
    };
    let file_name = given("file_name").unwrap_or(file_name);
    if bytes.is_empty() {
        return Err(eyre!("'{file_name}' is empty"));
    }
    if bytes.len() > ATTACHMENT_MAX_BYTES {
        return Err(eyre!(
            "'{file_name}' is {} bytes, over FreeAgent's 5 MB limit for a file",
            bytes.len()
        ));
    }
    Ok(FileInput {
        bytes,
        file_name,
        content_type: given("content_type").unwrap_or(content_type),
        description: given("description"),
    })
}

/// One file to attach, as FreeAgent's `{data, file_name, content_type,
/// description}`.
pub(super) fn attachment(spec: &Value) -> Result<Value> {
    let file = file_input(spec)?;
    let mut out = json!({
        "data": base64::engine::general_purpose::STANDARD.encode(&file.bytes),
        "file_name": file.file_name,
        "content_type": file.content_type,
    });
    if let Some(description) = file.description {
        out["description"] = json!(description);
    }
    Ok(out)
}
