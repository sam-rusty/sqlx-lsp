use std::sync::atomic::Ordering;

use tower_lsp::lsp_types::{
    DidChangeTextDocumentParams, DidCloseTextDocumentParams, DidOpenTextDocumentParams, MessageType,
};

use crate::document::{DocumentError, DocumentState, apply_content_changes};

use super::Backend;

impl Backend {
    pub(super) fn open_document(
        &self,
        params: DidOpenTextDocumentParams,
    ) -> Result<(), DocumentError> {
        let document = DocumentState::new(params.text_document.text, params.text_document.version)?;
        self.documents
            .insert(params.text_document.uri.to_string(), document);
        Ok(())
    }

    pub(super) async fn change_document(&self, params: DidChangeTextDocumentParams) {
        let key = params
            .text_document
            .text_document_identifier
            .uri
            .to_string();
        let new_version = params.text_document.version;
        let update = match self.documents.get_mut(&key) {
            None => Err((
                MessageType::Warning,
                format!("ignored a change for unopened document {key}"),
            )),
            Some(document) if new_version <= document.version => Err((
                MessageType::Warning,
                format!(
                    "ignored stale document version {new_version} for {key}; current version is {}",
                    document.version
                ),
            )),
            Some(mut document) => {
                let updated = apply_content_changes(document.text.clone(), params.content_changes)
                    .and_then(|text| DocumentState::new(text, new_version));
                match updated {
                    Ok(updated) => {
                        *document = updated;
                        Ok(())
                    }
                    Err(error) => Err((
                        MessageType::Error,
                        format!("could not apply edit to {key}: {error}"),
                    )),
                }
            }
        };

        if let Err((message_type, error)) = update {
            self.client.log_message(message_type, error).await;
            return;
        }

        // Editors normally pull fresh semantic tokens after didChange. Some clients also
        // rely on the standard refresh request, so send it when they advertise support.
        if self.semantic_refresh_supported.load(Ordering::Relaxed) {
            let _ = self.client.semantic_tokens_refresh().await;
        }
    }

    pub(super) fn close_document(&self, params: DidCloseTextDocumentParams) {
        self.documents.remove(params.text_document.uri.as_str());
    }
}
