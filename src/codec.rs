//! Provider wire families. History items are stored in the family's native
//! encoding so requests stream them without translation; a bot is bound to
//! one family for its lifetime.
use crate::{Result, fail};
use base64::Engine;
use serde_json::{Value, json};

/// An Anthropic cache breakpoint, an hour's or five minutes'. Every
/// breakpoint in one request takes the same lifetime: the API refuses a
/// longer one after a shorter one, and the request's own last breakpoint
/// comes after every other.
pub fn cache_control(hour: bool) -> Value {
    match hour {
        true => json!({"type":"ephemeral","ttl":"1h"}),
        false => json!({"type":"ephemeral"}),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Family {
    /// OpenAI Responses API and compatible gateways.
    Responses,
    /// Anthropic Messages API.
    Anthropic,
}

/// A picture sent with a person's words, as a client gave it: its media
/// type and its bytes in standard base64.
#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct Image {
    pub media_type: String,
    pub data: String,
}

/// A part of a tool result after its leading text, in the order the model
/// reads it: a picture, or words that follow one. A client's answer gives
/// them as `{"type":"text","text"}` and `{"type":"image","media_type","data"}`.
#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Part {
    Text { text: String },
    Image(Image),
}
impl Part {
    pub fn image(&self) -> Option<&Image> {
        match self {
            Part::Image(image) => Some(image),
            Part::Text { .. } => None,
        }
    }
}

/// The media types an [`Image`] may have: those both families take.
pub const IMAGE_TYPES: [&str; 4] = ["image/png", "image/jpeg", "image/gif", "image/webp"];
/// The most pictures one prompt or tool result may carry.
pub const IMAGES: usize = 20;
/// The most bytes a prompt's pictures may have together, decoded: what
/// Anthropic takes for one image, so one alone always fits.
pub const IMAGES_BYTES: usize = 5 << 20;

/// The longest side Anthropic's models see a picture at: larger ones are
/// scaled down to it.
pub const LONGEST_SIDE: u32 = 1568;

impl Image {
    /// Whether `data`, a picture's decoded bytes, starts as `media_type`
    /// says it does. Refused as `invalid_image`, naming the picture by its
    /// `index` among the prompt's.
    pub fn check_signature(media_type: &str, data: &[u8], index: usize) -> Result<()> {
        let matches = match media_type {
            "image/png" => data.starts_with(b"\x89PNG\r\n\x1a\n"),
            "image/jpeg" => data.starts_with(b"\xff\xd8\xff"),
            "image/gif" => data.starts_with(b"GIF8"),
            "image/webp" => data.starts_with(b"RIFF") && data.get(8..12) == Some(b"WEBP"),
            _ => false,
        };
        if !matches {
            return Err(crate::Error::with(
                "invalid_image",
                format!("images[{index}] data is not {media_type}"),
            )
            .facts(json!({"field":"images","index":index})));
        }
        Ok(())
    }

    /// What the picture weighs in context accounting: the bytes of text
    /// that cost as many input tokens, at four bytes a token. Its tokens are
    /// Anthropic's estimate, width × height / 750 once the longest side fits
    /// [`LONGEST_SIDE`], at most 1600; OpenAI's high detail counts fewer. A
    /// picture whose size cannot be read weighs the most.
    pub fn weight(&self) -> usize {
        const MOST_TOKENS: u64 = 1600;
        let size = base64::engine::general_purpose::STANDARD
            .decode(&self.data)
            .ok()
            .and_then(|bytes| {
                image::ImageReader::new(std::io::Cursor::new(bytes))
                    .with_guessed_format()
                    .ok()?
                    .into_dimensions()
                    .ok()
            });
        let tokens = size.map_or(MOST_TOKENS, |(width, height)| {
            let (width, height) = (u64::from(width), u64::from(height));
            let longest = width.max(height).max(1);
            let fit = u64::from(LONGEST_SIDE).min(longest);
            // Scaled so the longest side is `fit`, in whole pixels.
            let area = (width * fit / longest).max(1) * (height * fit / longest).max(1);
            area.div_ceil(750).min(MOST_TOKENS)
        });
        tokens as usize * 4
    }
}

/// What `images` add to the item they go in beyond their weight: their
/// encoded bytes less what they weigh, which is negative for a picture that
/// compresses to less than it costs. Context accounting leaves this out, so
/// a picture counts at its token cost rather than its size.
pub fn pictured(images: &[Image]) -> i64 {
    images
        .iter()
        .map(|image| image.data.len() as i64 - image.weight() as i64)
        .sum()
}

/// Provider-neutral tool description; each family encodes it differently.
#[derive(Clone, Debug)]
pub struct ToolSchema {
    pub name: std::borrow::Cow<'static, str>,
    pub description: std::borrow::Cow<'static, str>,
    pub parameters: Value,
    /// A Lark grammar its input follows. On Responses such a tool is a
    /// custom tool whose call is the free-form text itself; elsewhere a
    /// function taking that text as `input`.
    pub grammar: Option<std::borrow::Cow<'static, str>>,
}

impl Family {
    pub fn parse(name: &str) -> Option<Family> {
        match name {
            "responses" => Some(Family::Responses),
            "anthropic" => Some(Family::Anthropic),
            _ => None,
        }
    }
    /// The effort levels a bot of this family may be created with: the
    /// Responses `reasoning.effort` values and Anthropic's
    /// `output_config.effort` ones. Which of them a model takes is the
    /// provider's to say.
    pub fn efforts(self) -> &'static [&'static str] {
        match self {
            Family::Responses | Family::Anthropic => &["low", "medium", "high", "xhigh", "max"],
        }
    }
    /// Refuse a level no model of this family takes, naming the ones
    /// they do. Responses also takes `persistent`, on the models a
    /// provider says serve it (`Provider::check_effort`).
    pub fn check_effort(self, level: &str) -> Result<()> {
        if self == Family::Responses && level == crate::provider::PERSISTENT {
            return Ok(());
        }
        Self::check_effort_in(self.efforts(), level)
    }
    /// Refuse a level not in `efforts`, naming them.
    pub fn check_effort_in(efforts: &[&str], level: &str) -> Result<()> {
        if efforts.contains(&level) {
            return Ok(());
        }
        Err(crate::Error::with(
            "invalid_effort",
            format!("{level} is not one of {}", efforts.join(", ")),
        )
        .facts(json!({"efforts":efforts})))
    }
    /// The quota a model draws on. Dated snapshots and their alias share one
    /// allowance at both providers, so they share one pool: `gpt-5.6-luna`
    /// and `gpt-5.6-luna-2026-05-01`, `claude-sonnet-5` and
    /// `claude-sonnet-5-20260401`. Anything else is its own pool; a shared
    /// quota the provider does not name is still corrected by every
    /// response's headers, bounded by what is in flight.
    pub fn pool_key(self, model: &str) -> String {
        let stripped = match self {
            Family::Responses => model
                .rsplit_once('-')
                .filter(|(_, tail)| tail.len() == 2 && tail.bytes().all(|b| b.is_ascii_digit()))
                .and_then(|(head, _)| head.rsplit_once('-'))
                .filter(|(_, tail)| tail.len() == 2 && tail.bytes().all(|b| b.is_ascii_digit()))
                .and_then(|(head, _)| head.rsplit_once('-'))
                .filter(|(_, tail)| tail.len() == 4 && tail.bytes().all(|b| b.is_ascii_digit()))
                .map(|(head, _)| head),
            Family::Anthropic => model
                .rsplit_once('-')
                .filter(|(_, tail)| tail.len() == 8 && tail.bytes().all(|b| b.is_ascii_digit()))
                .map(|(head, _)| head),
        };
        stripped.unwrap_or(model).to_owned()
    }
    pub fn name(self) -> &'static str {
        match self {
            Family::Responses => "responses",
            Family::Anthropic => "anthropic",
        }
    }
    pub fn user_item(self, text: &str) -> Result<Vec<u8>> {
        self.user_item_with(text, &[])
    }
    /// A person's words and the pictures sent with them, the words first
    /// so `content[0].text` reads them.
    pub fn user_item_with(self, text: &str, images: &[Image]) -> Result<Vec<u8>> {
        self.user_item_from(text, &[], images)
    }
    /// A prompt's words, then what follows them (the line saying who sent
    /// it, the words it quotes), each its own part, then its pictures.
    pub fn user_item_from(self, text: &str, after: &[String], images: &[Image]) -> Result<Vec<u8>> {
        let part = |text: &str| match self {
            Family::Responses => json!({"type":"input_text","text":text}),
            Family::Anthropic => json!({"type":"text","text":text}),
        };
        let mut content = vec![part(text)];
        content.extend(after.iter().map(|text| part(text)));
        content.extend(images.iter().map(|image| self.image(image)));
        Ok(serde_json::to_vec(
            &json!({"role":"user","content":content}),
        )?)
    }
    /// The item answering a call; `custom` for a Responses custom tool's.
    pub fn tool_result_item(self, call_id: &str, custom: bool, output: &str) -> Result<Vec<u8>> {
        self.tool_result_item_with(call_id, custom, output, &[])
    }
    /// A tool's result with pictures after its text, as both families take
    /// them in a result: a list of parts in place of the text alone.
    pub fn tool_result_item_with(
        self,
        call_id: &str,
        custom: bool,
        output: &str,
        parts: &[Part],
    ) -> Result<Vec<u8>> {
        let text = |text: &str| match self {
            Family::Responses => json!({"type":"input_text","text":text}),
            Family::Anthropic => json!({"type":"text","text":text}),
        };
        let output = match parts {
            [] => json!(output),
            _ => Value::Array(
                // Words before the first picture lead, when there are any.
                (!output.is_empty())
                    .then(|| text(output))
                    .into_iter()
                    .chain(parts.iter().map(|part| match part {
                        Part::Text { text: words } => text(words),
                        Part::Image(image) => self.image(image),
                    }))
                    .collect(),
            ),
        };
        let item = match self {
            Family::Responses if custom => {
                json!({"type":"custom_tool_call_output","call_id":call_id,"output":output})
            }
            Family::Responses => {
                json!({"type":"function_call_output","call_id":call_id,"output":output})
            }
            Family::Anthropic => json!({"role":"user","content":[
                {"type":"tool_result","tool_use_id":call_id,"content":output}]}),
        };
        Ok(serde_json::to_vec(&item)?)
    }
    /// The pictures among a user item's `content`, as [`Family::image`]
    /// wrote them: what a prompt was sent with, read back from its item.
    pub fn images_in(self, content: &[Value]) -> Vec<Image> {
        content
            .iter()
            .filter_map(|part| match self {
                Family::Responses if part["type"] == "input_image" => {
                    let url = part["image_url"].as_str()?.strip_prefix("data:")?;
                    let (media_type, data) = url.split_once(";base64,")?;
                    Some(Image {
                        media_type: media_type.to_owned(),
                        data: data.to_owned(),
                    })
                }
                Family::Anthropic if part["type"] == "image" => Some(Image {
                    media_type: part["source"]["media_type"].as_str()?.to_owned(),
                    data: part["source"]["data"].as_str()?.to_owned(),
                }),
                _ => None,
            })
            .collect()
    }
    fn image(self, image: &Image) -> Value {
        match self {
            Family::Responses => json!({"type":"input_image",
                "image_url":format!("data:{};base64,{}", image.media_type, image.data)}),
            Family::Anthropic => json!({"type":"image","source":{"type":"base64",
                "media_type":image.media_type,"data":image.data}}),
        }
    }
    /// The request's `tools`. `grammars`: the endpoint takes OpenAI's
    /// custom tools, so a grammar tool is declared as one; elsewhere it is
    /// a function taking its text as `input`, as on Anthropic.
    pub fn tools(self, tools: &[ToolSchema], grammars: bool) -> Value {
        let encoded: Vec<Value> = tools
            .iter()
            .map(|tool| match self {
                Family::Responses
                    if let Some(grammar) = tool.grammar.as_ref().filter(|_| grammars) =>
                {
                    json!({"type":"custom",
                    "name":tool.name,"description":tool.description,
                    "format":{"type":"grammar","syntax":"lark","definition":grammar}})
                }
                Family::Responses => json!({"type":"function","name":tool.name,
                    "description":tool.description,"parameters":tool.parameters,"strict":false}),
                Family::Anthropic => json!({"name":tool.name,"description":tool.description,
                    "input_schema":tool.parameters}),
            })
            .collect();
        Value::Array(encoded)
    }
}

/// Split `provider/model-id` at the first slash. Model IDs may contain slashes.
pub fn split_model(reference: &str) -> Result<(&str, &str)> {
    match reference.split_once('/') {
        Some((provider, model))
            if !provider.is_empty()
                && !model.is_empty()
                && provider.len() <= 64
                && model.len() <= 256
                && provider
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') =>
        {
            Ok((provider, model))
        }
        _ => fail("invalid_model_reference"),
    }
}

/// A bounded view of a call's arguments for whoever judges it: each
/// top-level field's value cut to `max` characters, at most `fields` of
/// them, decoding nothing past what it keeps. A string keeps its text; any
/// other value is itself, or its JSON text so far when longer. `arguments`
/// is null when the text is not a JSON object, which no tool accepts;
/// `arguments_cut` names the fields cut short, and `arguments_omitted`
/// counts those left out (past the limit, repeated, or with a name over
/// 128 bytes).
pub fn field_previews(arguments: &str, fields: usize, max: usize) -> Value {
    use serde::de::{Deserializer as _, IgnoredAny, MapAccess, Visitor};
    use serde_json::value::RawValue;
    struct Fields {
        fields: usize,
        max: usize,
        shown: serde_json::Map<String, Value>,
        cut: Vec<String>,
        omitted: usize,
    }
    impl<'de> Visitor<'de> for &mut Fields {
        type Value = ();
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("a JSON object")
        }
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> std::result::Result<(), A::Error> {
            while let Some(name) = map.next_key::<String>()? {
                if self.shown.len() == self.fields
                    || name.len() > 128
                    || self.shown.contains_key(&name)
                {
                    map.next_value::<IgnoredAny>()?;
                    self.omitted += 1;
                    continue;
                }
                let raw = map.next_value::<&'de RawValue>()?.get();
                let (value, cut) = if raw.starts_with('"') {
                    let (text, cut) = json_string_prefix(raw, self.max);
                    (Value::String(text), cut)
                } else {
                    match raw.char_indices().nth(self.max) {
                        Some((end, _)) => (Value::String(raw[..end].to_owned()), true),
                        None => (
                            serde_json::from_str(raw)
                                .unwrap_or_else(|_| Value::String(raw.to_owned())),
                            false,
                        ),
                    }
                };
                if cut {
                    self.cut.push(name.clone());
                }
                self.shown.insert(name, value);
            }
            Ok(())
        }
    }
    let mut seen = Fields {
        fields,
        max,
        shown: serde_json::Map::new(),
        cut: Vec::new(),
        omitted: 0,
    };
    let mut parser = serde_json::Deserializer::from_str(arguments);
    let object = parser
        .deserialize_map(&mut seen)
        .and_then(|()| parser.end())
        .is_ok();
    if !object {
        return json!({"arguments":null,"arguments_cut":[],"arguments_omitted":0});
    }
    json!({"arguments":seen.shown,"arguments_cut":seen.cut,"arguments_omitted":seen.omitted})
}
/// The first `max` characters of a JSON string literal, and whether more
/// follow, decoding nothing past them. The literal may be cut short; a lone
/// surrogate reads as U+FFFD.
pub fn json_string_prefix(literal: &str, max: usize) -> (String, bool) {
    fn hex(digits: &str) -> u32 {
        u32::from_str_radix(digits.get(..4).unwrap_or_default(), 16).unwrap_or(0xFFFD)
    }
    let (mut out, mut count) = (String::new(), 0);
    let mut chars = literal[1..].chars();
    loop {
        let c = match chars.next() {
            None | Some('"') => return (out, false),
            Some('\\') => match chars.next() {
                Some('n') => '\n',
                Some('t') => '\t',
                Some('r') => '\r',
                Some('b') => '\u{8}',
                Some('f') => '\u{c}',
                Some('u') => {
                    let high = hex(chars.as_str());
                    chars.nth(3);
                    // A high surrogate pairs only with a low one right after it.
                    let low = chars.as_str().strip_prefix("\\u").map_or(0, hex);
                    let code =
                        if (0xD800..0xDC00).contains(&high) && (0xDC00..0xE000).contains(&low) {
                            chars.nth(5);
                            0x10000 + ((high - 0xD800) << 10) + (low - 0xDC00)
                        } else {
                            high
                        };
                    char::from_u32(code).unwrap_or('\u{FFFD}')
                }
                Some(c) => c,
                None => return (out, false),
            },
            Some(c) => c,
        };
        if count == max {
            return (out, true);
        }
        out.push(c);
        count += 1;
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn dated_snapshots_share_their_alias_pool() {
        use super::Family;
        assert_eq!(
            Family::Responses.pool_key("gpt-5.6-luna-2026-05-01"),
            "gpt-5.6-luna"
        );
        assert_eq!(Family::Responses.pool_key("gpt-5.6-luna"), "gpt-5.6-luna");
        assert_eq!(Family::Responses.pool_key("o3-mini-2025-01-31"), "o3-mini");
        assert_eq!(
            Family::Anthropic.pool_key("claude-sonnet-5-20260401"),
            "claude-sonnet-5"
        );
        assert_eq!(
            Family::Anthropic.pool_key("claude-sonnet-5"),
            "claude-sonnet-5"
        );
        // Not dates: version numbers and short numeric tails stay distinct.
        assert_eq!(
            Family::Anthropic.pool_key("claude-haiku-4-5"),
            "claude-haiku-4-5"
        );
        assert_eq!(Family::Responses.pool_key("gpt-4-32k"), "gpt-4-32k");
    }
    use super::*;
    #[test]
    fn a_picture_weighs_its_estimated_tokens() {
        let png = |width: u32, height: u32| {
            let mut bytes = Vec::new();
            image::RgbImage::new(width, height)
                .write_to(
                    &mut std::io::Cursor::new(&mut bytes),
                    image::ImageFormat::Png,
                )
                .unwrap();
            Image {
                media_type: "image/png".into(),
                data: base64::engine::general_purpose::STANDARD.encode(bytes),
            }
        };
        // 40 × 30 is 1200 pixels: 2 tokens.
        assert_eq!(png(40, 30).weight(), 8);
        // 1000 × 600 is 800 tokens.
        assert_eq!(png(1000, 600).weight(), 3200);
        // 3000 × 2000 is seen at 1568 × 1045, past the 1600 tokens most.
        assert_eq!(png(3000, 2000).weight(), 6400);
        // A picture whose size cannot be read weighs the most.
        let unreadable = Image {
            media_type: "image/png".into(),
            data: "iVBORw0KGgo=".into(),
        };
        assert_eq!(unreadable.weight(), 6400);
        // What a picture adds beyond its weight is left out of accounting;
        // one smaller than its weight still counts at its weight.
        let shot = png(40, 30);
        assert_eq!(
            pictured(std::slice::from_ref(&shot)),
            shot.data.len() as i64 - 8
        );
        assert_eq!(pictured(&[unreadable]), 12 - 6400);
    }
    #[test]
    fn pictures_follow_the_words_in_each_familys_shape() {
        let images = [Image {
            media_type: "image/png".into(),
            data: "iVBO".into(),
        }];
        let item = |family: Family| -> Value {
            serde_json::from_slice(&family.user_item_with("look", &images).unwrap()).unwrap()
        };
        assert_eq!(
            item(Family::Responses)["content"],
            json!([{"type":"input_text","text":"look"},
                {"type":"input_image","image_url":"data:image/png;base64,iVBO"}])
        );
        assert_eq!(
            item(Family::Anthropic)["content"],
            json!([{"type":"text","text":"look"},
                {"type":"image","source":{"type":"base64","media_type":"image/png","data":"iVBO"}}])
        );
        assert_eq!(
            Family::Anthropic.user_item("look").unwrap(),
            Family::Anthropic.user_item_with("look", &[]).unwrap()
        );
        // A result's pictures follow its text the same way.
        let result = |family: Family| -> Value {
            serde_json::from_slice(
                &family
                    .tool_result_item_with(
                        "c1",
                        false,
                        "a.png",
                        &images.iter().cloned().map(Part::Image).collect::<Vec<_>>(),
                    )
                    .unwrap(),
            )
            .unwrap()
        };
        assert_eq!(
            result(Family::Responses)["output"],
            json!([{"type":"input_text","text":"a.png"},
                {"type":"input_image","image_url":"data:image/png;base64,iVBO"}])
        );
        assert_eq!(
            result(Family::Anthropic)["content"][0]["content"][1]["source"]["data"],
            "iVBO"
        );
        // A client's parts keep their order; a result that opens with a
        // picture has no empty text before it.
        let parts = [
            Part::Image(images[0].clone()),
            Part::Text {
                text: "then".into(),
            },
        ];
        let item: Value = serde_json::from_slice(
            &Family::Anthropic
                .tool_result_item_with("c1", false, "", &parts)
                .unwrap(),
        )
        .unwrap();
        let content = &item["content"][0]["content"];
        assert_eq!(
            (content[0]["type"].as_str(), &content[1]),
            (Some("image"), &json!({"type":"text","text":"then"}))
        );
        assert_eq!(content.as_array().map(Vec::len), Some(2));
    }
    #[test]
    fn previews_cut_each_field_so_a_long_one_hides_no_other() {
        let content = "x".repeat(5000);
        let preview = field_previews(
            &json!({"content":content,"path":"a.txt","replace_all":true,"limits":[1,2]})
                .to_string(),
            8,
            2048,
        );
        assert_eq!(preview["arguments"]["path"], "a.txt");
        assert_eq!(preview["arguments"]["replace_all"], true);
        assert_eq!(preview["arguments"]["limits"], json!([1, 2]));
        assert_eq!(
            preview["arguments"]["content"].as_str().map(str::len),
            Some(2048)
        );
        assert_eq!(preview["arguments_cut"], json!(["content"]));
        assert_eq!(preview["arguments_omitted"], 0);
        // A long non-string value is its JSON text so far.
        let nested = field_previews(r#"{"a":{"b":"cdefgh"}}"#, 8, 6);
        assert_eq!(nested["arguments"]["a"], r#"{"b":""#);
        assert_eq!(nested["arguments_cut"], json!(["a"]));
        // Fields past the limit, repeated names, and long names are counted.
        let many = field_previews(
            &format!(r#"{{"a":1,"b":2,"a":3,"{}":4,"c":5}}"#, "n".repeat(129)),
            2,
            64,
        );
        assert_eq!(many["arguments"], json!({"a":1,"b":2}));
        assert_eq!(many["arguments_omitted"], 3);
        for text in ["[1]", "\"s\"", "{\"a\":", "{} x"] {
            assert_eq!(
                field_previews(text, 8, 64)["arguments"],
                Value::Null,
                "{text}"
            );
        }
    }
    #[test]
    fn model_references_name_a_provider_then_a_model_id() {
        assert_eq!(
            split_model("openrouter/anthropic/claude").unwrap(),
            ("openrouter", "anthropic/claude")
        );
        assert!(split_model("no-slash").is_err());
        assert!(split_model("/model").is_err());
        assert!(split_model("bad name/model").is_err());
    }
    #[test]
    fn families_encode_the_same_facts_differently() {
        let responses: Value = serde_json::from_slice(
            &Family::Responses
                .tool_result_item("c1", false, "out")
                .unwrap(),
        )
        .unwrap();
        assert_eq!(responses["type"], "function_call_output");
        let anthropic: Value = serde_json::from_slice(
            &Family::Anthropic
                .tool_result_item("c1", false, "out")
                .unwrap(),
        )
        .unwrap();
        assert_eq!(anthropic["content"][0]["tool_use_id"], "c1");
        // A custom tool is answered and declared in its own shape on
        // Responses, and as a function taking its text elsewhere.
        let custom: Value = serde_json::from_slice(
            &Family::Responses
                .tool_result_item("c1", true, "out")
                .unwrap(),
        )
        .unwrap();
        assert_eq!(custom["type"], "custom_tool_call_output");
        let patch = ToolSchema {
            name: "apply_patch".into(),
            description: "d".into(),
            parameters: json!({"type":"object","properties":{"input":{"type":"string"}}}),
            grammar: Some("start: \"x\"".into()),
        };
        let declared = Family::Responses.tools(std::slice::from_ref(&patch), true);
        assert_eq!(declared[0]["type"], "custom");
        assert_eq!(declared[0]["format"]["definition"], "start: \"x\"");
        // An endpoint that takes no custom tools gets a function.
        let declared = Family::Responses.tools(std::slice::from_ref(&patch), false);
        assert_eq!(declared[0]["type"], "function");
        assert_eq!(
            declared[0]["parameters"]["properties"]["input"]["type"],
            "string"
        );
        let declared = Family::Anthropic.tools(std::slice::from_ref(&patch), true);
        assert_eq!(
            declared[0]["input_schema"]["properties"]["input"]["type"],
            "string"
        );
    }
}
