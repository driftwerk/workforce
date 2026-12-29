//! A finished file, kept as an artifact of the conversation that asked for
//! it: delivered there, and named by its id to `compose_video`,
//! `trim_video`, `generate_video` and whatever else takes one.

use eyre::{eyre, Result};
use serde_json::{json, Value};
use workforce_agent::artifacts::{
    download_filename, download_marker, extension_for_mime, global_store, ArtifactBody,
    ArtifactDescriptor, ArtifactId, ContentType, ATTACHMENT_TTL,
};
use workforce_agent::runner::CURRENT_AGENT_ID;
use workforce_agent::tools::image_gen::GENERATED_IMAGES_KEY;

/// A file's bytes and the type they say they are.
#[derive(Debug)]
pub struct Media {
    pub bytes: Vec<u8>,
    pub mime: &'static str,
}

/// A file kept as an artifact.
#[derive(Debug, Clone)]
pub struct Staged {
    pub id: ArtifactId,
    pub mime: &'static str,
    pub filename: String,
    pub bytes: u64,
}

/// The agent this call is made by.
pub fn current_agent() -> Result<String> {
    CURRENT_AGENT_ID
        .try_with(Clone::clone)
        .ok()
        .filter(|id| !id.is_empty())
        .ok_or_else(|| eyre!("no agent context for this call; there is nowhere to put the file"))
}

/// Whether a file could be kept now, asked before anything is paid for.
pub fn ready() -> Result<()> {
    current_agent()?;
    global_store()
        .map(|_| ())
        .ok_or_else(|| eyre!("the artifact store is not configured, so nothing was made"))
}

/// Keeps `media`, made by tool `producer`, for the current conversation and
/// person, a day long like a file they sent themselves.
pub fn stage(producer: &str, stem: &str, media: Media) -> Result<Staged> {
    let agent = current_agent()?;
    let store = global_store().ok_or_else(|| eyre!("the artifact store is not configured"))?;
    let filename = download_filename(stem, extension_for_mime(media.mime));
    let bytes = media.bytes.len() as u64;
    let descriptor =
        ArtifactDescriptor::from_context(producer, ContentType::OctetStream, agent.clone())
            .with_ttl(ATTACHMENT_TTL)
            .with_file_meta(filename.clone(), media.mime);
    let handle = store
        .write(&agent, descriptor, ArtifactBody::Bytes(media.bytes))
        .map_err(|e| eyre!("the finished file couldn't be kept: {e}"))?;
    Ok(Staged {
        id: handle.id,
        mime: media.mime,
        filename,
        bytes,
    })
}

/// What a tool answers for `files` it made: each one's artifact id, and,
/// where `deliver`, the marker that puts them in the chat.
pub fn answer(files: &[Staged], deliver: bool) -> Value {
    let list: Vec<Value> = files
        .iter()
        .map(|f| download_marker(&f.id, f.mime, &f.filename, f.bytes))
        .collect();
    let note = match deliver {
        true => {
            "Delivered to this conversation as a file; you will not see its contents. Pass an \
             artifact_id to compose_video, trim_video or another tool to use it again."
        }
        false => {
            "Kept but not shown in the conversation. Pass an artifact_id to compose_video, \
             trim_video or messaging.send_file to use it."
        }
    };
    let mut out = json!({ "files": list, "note": note });
    if deliver {
        out[GENERATED_IMAGES_KEY] = out["files"].clone();
    }
    out
}

#[cfg(test)]
mod tests {
    use workforce_agent::runner::{CURRENT_SESSION_ID, CURRENT_USER_ID};
    use workforce_agent::tools::image_gen::parse_generated_images;

    use super::*;
    use crate::adapters::test_support::fresh_agent_id;
    use crate::adapters::utils::resolve_staged_file;

    fn mp3() -> Media {
        Media {
            bytes: b"ID3\x04sound".to_vec(),
            mime: "audio/mpeg",
        }
    }

    #[tokio::test]
    async fn a_file_is_kept_for_its_conversation_and_person_and_delivered() {
        let agent = fresh_agent_id("media");
        let as_person = |person: &'static str| {
            let agent = agent.clone();
            move |id: String| {
                CURRENT_USER_ID.sync_scope(person.into(), || resolve_staged_file(&agent, &id))
            }
        };
        let staged = CURRENT_AGENT_ID.sync_scope(agent.clone(), || {
            CURRENT_USER_ID.sync_scope("robin".into(), || {
                CURRENT_SESSION_ID
                    .sync_scope("s1".into(), || stage("x.speech", "hello there", mp3()))
            })
        });
        let staged = staged.unwrap();
        assert_eq!(staged.filename, "hello-there.mp3");
        let id = staged.id.as_str().to_string();
        assert_eq!(as_person("robin")(id.clone()).unwrap().mime, "audio/mpeg");
        assert!(as_person("sam")(id).is_err());

        let shown = parse_generated_images(&answer(std::slice::from_ref(&staged), true));
        assert_eq!(shown[0].filename.as_deref(), Some("hello-there.mp3"));
        assert!(parse_generated_images(&answer(&[staged], false)).is_empty());
    }

    #[test]
    fn nothing_is_made_with_no_agent_to_give_it_to() {
        assert!(ready().is_err());
        assert!(stage("x.speech", "a", mp3()).is_err());
    }
}
