use crate::provider::{Error, Request, responses};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub(super) fn options(request: &Request) -> responses::Options {
    responses::options(&Request {
        max_output_tokens: None,
        ..*request
    })
}

#[derive(Serialize)]
pub(super) struct Body<'a> {
    #[serde(flatten)]
    pub(super) response: responses::Payload<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) client_metadata: Option<BTreeMap<String, String>>,
}

pub(in crate::provider) fn http_body(
    request: &Request,
    client_metadata: Option<BTreeMap<String, String>>,
) -> Result<Vec<u8>, Error> {
    let options = options(request);
    let input = options.input(request, 0).map_err(Error::image_file)?;
    serde_json::to_vec(&Body {
        response: options.payload(input),
        client_metadata,
    })
    .map_err(Error::encode_request)
}

#[derive(Serialize)]
pub(super) struct Create<'a> {
    #[serde(rename = "type")]
    pub(super) kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) previous_response_id: Option<&'a str>,
    #[serde(flatten)]
    pub(super) request: Body<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) generate: Option<bool>,
}

#[derive(Deserialize)]
pub(in crate::provider) struct TurnEnd {
    end_turn: Option<bool>,
}

impl responses::TerminalPolicy for TurnEnd {
    const STREAMED_OUTPUT_ONLY: bool = true;

    fn continues(&self) -> bool {
        self.end_turn == Some(false)
    }
    fn resume_incomplete(reason: &str) -> bool {
        reason == "interrupted"
    }
}

pub(in crate::provider) type Stream = responses::ResponseStream<TurnEnd>;
