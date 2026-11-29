//! One web search on the ChatGPT subscription (the old app's
//! `server/web-search.js` and `web-search-plugin.js`).
//!
//! The old app gave every agent a `web_search` function tool whose search ran
//! here: one Responses request asks a GPT model to search with OpenAI's hosted
//! `web_search` tool and write a digest of what it found. The digest becomes
//! the result's summary and the searched pages its sources. The hosted tool is
//! not put into the task's own request: there the search items would have to
//! be replayed with `store: false`, and the other routes (API key, DeepSeek,
//! local models) could not search at all.

use ad_core::CancellationToken;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::error::{ErrorKind, ProviderError};
use crate::events::{Flow, Processor};
use crate::models::CodexModel;
use crate::provider::CodexProvider;
use crate::request::Route;

/// The model that searches when the account offers it (web-search.js).
pub const SEARCH_MODEL: &str = "gpt-6-luna";

const INSTRUCTIONS: &str = "You are the web search backend of another AI agent. Search the web for the query with the web_search tool; search again with a refined query when the first results are thin. Then write a compact, factual digest of what the sources say about the query: the key facts, names, versions, dates and numbers, each followed by its source as a markdown link. Say when sources disagree or look outdated. Do not answer from memory, add a preamble, or ask questions. Write in the language of the query.";

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct WebSource {
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

/// What one search found (dsh's `ctx.web` result shape).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct WebSearchResult {
    /// The searching model's digest, with markdown links to its sources.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    /// Cited pages first, with their titles, then the other pages the search read.
    pub sources: Vec<WebSource>,
    pub truncated: bool,
}

/// The Responses request for one search.
pub fn search_request(query: &str, model: &str) -> Value {
    json!({
        "model": model,
        "store": false,
        "stream": true,
        "instructions": INSTRUCTIONS,
        "input": [{ "role": "user", "content": [{ "type": "input_text", "text": query }] }],
        "tools": [{ "type": "web_search" }],
        "tool_choice": "auto",
        "include": ["web_search_call.action.sources"],
        "reasoning": { "effort": "low" },
    })
}

/// Drops the tracking parameter OpenAI adds to cited links.
pub fn clean_url(url: &str) -> String {
    let Some((base, query)) = url.split_once('?') else {
        return url.to_owned();
    };
    let (query, fragment) = match query.split_once('#') {
        Some((query, fragment)) => (query, Some(fragment)),
        None => (query, None),
    };
    let pairs: Vec<&str> = query.split('&').collect();
    if !pairs.contains(&"utm_source=openai") {
        return url.to_owned();
    }
    let kept: Vec<&str> = pairs
        .into_iter()
        .filter(|pair| *pair != "utm_source=openai" && !pair.is_empty())
        .collect();
    let mut clean = base.to_owned();
    if !kept.is_empty() {
        clean.push('?');
        clean.push_str(&kept.join("&"));
    }
    if let Some(fragment) = fragment {
        clean.push('#');
        clean.push_str(fragment);
    }
    clean
}

/// The search result from the finished output items. Like the old app, a
/// response without a `web_search_call` is a failure: the model answered from
/// memory.
pub fn search_from_items(items: &[Value]) -> Result<WebSearchResult, String> {
    let mut searched = false;
    let mut text = String::new();
    let mut cited = Vec::new();
    let mut read = Vec::new();
    for item in items {
        match item["type"].as_str() {
            Some("web_search_call") => {
                searched = true;
                for source in item["action"]["sources"].as_array().into_iter().flatten() {
                    if let Some(url) = source["url"].as_str().filter(|u| !u.is_empty()) {
                        read.push(WebSource {
                            url: url.to_owned(),
                            title: None,
                        });
                    }
                }
            }
            Some("message") => {
                for part in item["content"].as_array().into_iter().flatten() {
                    if let Some(piece) = part["text"].as_str() {
                        text.push_str(piece);
                    }
                    for note in part["annotations"].as_array().into_iter().flatten() {
                        let url = note["url"].as_str().filter(|u| !u.is_empty());
                        if let (Some("url_citation"), Some(url)) = (note["type"].as_str(), url) {
                            cited.push(WebSource {
                                url: url.to_owned(),
                                title: note["title"]
                                    .as_str()
                                    .filter(|t| !t.is_empty())
                                    .map(str::to_owned),
                            });
                        }
                    }
                }
            }
            _ => {}
        }
    }
    if !searched {
        let said = text.trim();
        return Err(match said.is_empty() {
            true => "the model did not search the web".to_owned(),
            false => format!(
                "the model did not search the web; it said: {}",
                said.chars().take(300).collect::<String>()
            ),
        });
    }
    let mut seen = std::collections::HashSet::new();
    let mut sources = Vec::new();
    for source in cited.into_iter().chain(read) {
        let url = clean_url(&source.url);
        if seen.insert(url.clone()) {
            sources.push(WebSource { url, ..source });
        }
    }
    let content = strip_tracking(&text).trim().to_owned();
    Ok(WebSearchResult {
        content: (!content.is_empty()).then_some(content),
        sources,
        truncated: false,
    })
}

/// `?utm_source=openai` at the end of a link in the digest's text.
fn strip_tracking(text: &str) -> String {
    const MARK: &str = "?utm_source=openai";
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(MARK) {
        let after = &rest[at + MARK.len()..];
        let ends_link = after
            .chars()
            .next()
            .is_none_or(|c| matches!(c, ')' | ']' | '>') || c.is_whitespace());
        out.push_str(&rest[..at]);
        if !ends_link {
            out.push_str(MARK);
        }
        rest = after;
    }
    out.push_str(rest);
    out
}

/// The searching model: Luna when the account lists it, else the account's
/// first listed model (web-search-plugin.js).
pub fn search_model(models: &[CodexModel]) -> Option<&CodexModel> {
    let listed = || models.iter().filter(|model| model.listed);
    listed()
        .find(|model| model.id == SEARCH_MODEL)
        .or_else(|| listed().next())
}

impl CodexProvider {
    /// Runs one search. It is billed to the ChatGPT plan like a task's request.
    pub async fn web_search(
        &self,
        query: &str,
        cancel: &CancellationToken,
    ) -> Result<WebSearchResult, ProviderError> {
        let aborted = || ProviderError::new(ErrorKind::Aborted, "ChatGPT web search aborted");
        let search = async {
            let models = self.list_models().await?;
            let model = search_model(&models).ok_or_else(|| {
                ProviderError::new(
                    ErrorKind::Other,
                    "ChatGPT account has no available search model",
                )
            })?;
            self.search_with(query, model).await
        };
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(aborted()),
            result = search => result,
        }
    }

    async fn search_with(
        &self,
        query: &str,
        model: &CodexModel,
    ) -> Result<WebSearchResult, ProviderError> {
        let body = search_request(query, &model.id);
        // No session: one search is one HTTP request, as in the old app.
        let mut events = self.open_once(body).await?;
        let mut processor = Processor::new(Route::ChatGpt, &model.model_ref(Some("low".into())));
        let mut items = Vec::new();
        let mut ignored = Vec::new();
        while let Some(event) = events.next().await? {
            if event["type"] == "response.output_item.done" {
                items.push(event["item"].clone());
            }
            // The task's own event handling, for its checks of failed and
            // unfinished responses.
            if processor.handle(&event, &mut ignored)? == Flow::Done {
                return search_from_items(&items).map_err(|message| {
                    ProviderError::new(ErrorKind::Other, format!("ChatGPT {message}"))
                });
            }
            ignored.clear();
        }
        Err(processor.interrupted())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracking_is_dropped_from_links_only() {
        assert_eq!(
            clean_url("https://a.example/x?utm_source=openai"),
            "https://a.example/x"
        );
        assert_eq!(
            clean_url("https://a.example/x?q=1&utm_source=openai#top"),
            "https://a.example/x?q=1#top"
        );
        assert_eq!(
            clean_url("https://a.example/x?utm_source=news"),
            "https://a.example/x?utm_source=news"
        );
        assert_eq!(
            strip_tracking("[a](https://a.example/x?utm_source=openai) and ?utm_source=openaix"),
            "[a](https://a.example/x) and ?utm_source=openaix"
        );
    }

    #[test]
    fn cited_sources_come_first_and_once() {
        let items = [
            json!({ "type": "web_search_call", "action": { "type": "search", "sources": [
                { "type": "url", "url": "https://b.example/" },
                { "type": "url", "url": "https://a.example/?utm_source=openai" },
            ] } }),
            json!({ "type": "message", "content": [{ "type": "output_text",
                "text": "A says so ([A](https://a.example/?utm_source=openai)).",
                "annotations": [{ "type": "url_citation", "url": "https://a.example/?utm_source=openai", "title": "A" }] }] }),
        ];
        let result = search_from_items(&items).unwrap();
        assert_eq!(
            result.content.as_deref(),
            Some("A says so ([A](https://a.example/)).")
        );
        let urls: Vec<_> = result
            .sources
            .iter()
            .map(|s| (s.url.as_str(), s.title.as_deref()))
            .collect();
        assert_eq!(
            urls,
            [
                ("https://a.example/", Some("A")),
                ("https://b.example/", None)
            ]
        );
    }

    #[test]
    fn an_answer_without_a_search_fails() {
        let items = [
            json!({ "type": "message", "content": [{ "type": "output_text", "text": "I know this." }] }),
        ];
        assert_eq!(
            search_from_items(&items).unwrap_err(),
            "the model did not search the web; it said: I know this."
        );
    }
}
