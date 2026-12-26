use std::collections::BTreeMap;
use std::collections::btree_map::Entry;

use betterlite_http::proxy::limits::body_text::DecodeError;
use betterlite_http::proxy::limits::body_text::body_text;
use betterlite_http::proxy::limits::body_text::decode_value;
use betterlite_http::proxy::limits::body_text::header_encoding;
use betterlite_http::proxy::outbound::text_headers;
use http::header::{CONTENT_TYPE, HeaderMap, HeaderValue};
use url::Url;

use crate::api::fal::video_prepare::VideoHeaders;
use crate::api::fal::video_prepare::decode::{FalVideoReply, decode_fal_video_reply};
use crate::api::fal::video_prepare::error::get_error_class;

use super::UpstreamReply;
use super::error::VideoResultsError;
use super::text::{error_text, result_error};
use super::transport::{VideoClients, VideoTransport};
use betterlite_http::client_kind::ClientKind;

pub async fn content_response<T>(
    clients: &VideoClients<'_, T>,
    kind: ClientKind,
    reply: &UpstreamReply,
) -> Result<Vec<u8>, VideoResultsError>
where
    T: VideoTransport + Sync,
{
    if let Some(message) = result_error(reply.status, &reply.body) {
        return Err(VideoResultsError::Upstream(get_error_class(
            &message,
            reply.status,
            &reply.headers,
        )));
    }
    let decoded = decode_fal_video_reply(reply.status, &reply.headers, &reply.body)?;
    let url = extract_video_url(&decoded)?;
    let artifact = Url::parse(&url).map_err(VideoResultsError::ArtifactUrl)?;
    // LiteLLM fetches the provider-produced artifact from a freshly built client and forwards none of the queue credentials
    let response = clients
        .for_kind(kind)
        .get(artifact, HeaderMap::new())
        .await
        .map_err(VideoResultsError::ArtifactTransport)?;
    if !(200..=299).contains(&response.status) {
        let text = artifact_text(&response.headers, &response.body)
            .map_err(VideoResultsError::ArtifactDecode)?;
        return Err(VideoResultsError::ArtifactStatus {
            status: response.status,
            headers: joined_headers(&response.headers),
            text,
        });
    }
    Ok(response.body)
}

const CODEC_ALIASES: &str = concat!(
    "1250=cp1250 1251=cp1251 1252=cp1252 1253=cp1253 1254=cp1254 1255=cp1255 1256=cp1256 1257=cp1257 ",
    "1258=cp1258 646=ascii 866=cp866 8859=latin_1 932=cp932 936=gbk 949=cp949 950=cp950 ",
    "ansi_x3.4_1968=ascii ansi_x3.4_1986=ascii ansi_x3_4_1968=ascii arabic=iso8859_6 ",
    "asmo_708=iso8859_6 big5_hkscs=big5hkscs big5_tw=big5 chinese=gb2312 cp367=ascii cp65001=utf_8 ",
    "cp819=latin_1 cp936=gbk csascii=ascii csbig5=big5 csibm866=cp866 csiso2022jp=iso2022_jp ",
    "csiso58gb231280=gb2312 csisolatin1=latin_1 csisolatin2=iso8859_2 csisolatin3=iso8859_3 ",
    "csisolatin4=iso8859_4 csisolatin5=iso8859_9 csisolatin6=iso8859_10 csisolatinarabic=iso8859_6 ",
    "csisolatincyrillic=iso8859_5 csisolatingreek=iso8859_7 csisolatinhebrew=iso8859_8 cskoi8r=koi8_r ",
    "csshiftjis=shift_jis cyrillic=iso8859_5 ecma_114=iso8859_6 ecma_118=iso8859_7 elot_928=iso8859_7 ",
    "euc_cn=gb2312 euccn=gb2312 eucgb2312_cn=gb2312 eucjp=euc_jp euckr=euc_kr gb18030_2000=gb18030 ",
    "gb2312_1980=gb2312 gb2312_80=gb2312 greek=iso8859_7 greek8=iso8859_7 hebrew=iso8859_8 ",
    "hkscs=big5hkscs ibm367=ascii ibm819=latin_1 ibm866=cp866 iso2022jp=iso2022_jp iso646_us=ascii ",
    "iso8859=latin_1 iso8859_1=latin_1 iso_2022_jp=iso2022_jp iso_646.irv_1991=ascii ",
    "iso_8859_1=latin_1 iso_8859_10=iso8859_10 iso_8859_10_1992=iso8859_10 iso_8859_11=iso8859_11 ",
    "iso_8859_11_2001=iso8859_11 iso_8859_13=iso8859_13 iso_8859_14=iso8859_14 ",
    "iso_8859_14_1998=iso8859_14 iso_8859_15=iso8859_15 iso_8859_16=iso8859_16 ",
    "iso_8859_16_2001=iso8859_16 iso_8859_1_1987=latin_1 iso_8859_2=iso8859_2 ",
    "iso_8859_2_1987=iso8859_2 iso_8859_3=iso8859_3 iso_8859_3_1988=iso8859_3 iso_8859_4=iso8859_4 ",
    "iso_8859_4_1988=iso8859_4 iso_8859_5=iso8859_5 iso_8859_5_1988=iso8859_5 iso_8859_6=iso8859_6 ",
    "iso_8859_6_1987=iso8859_6 iso_8859_7=iso8859_7 iso_8859_7_1987=iso8859_7 iso_8859_8=iso8859_8 ",
    "iso_8859_8_1988=iso8859_8 iso_8859_9=iso8859_9 iso_8859_9_1989=iso8859_9 iso_celtic=iso8859_14 ",
    "iso_ir_100=latin_1 iso_ir_101=iso8859_2 iso_ir_109=iso8859_3 iso_ir_110=iso8859_4 ",
    "iso_ir_126=iso8859_7 iso_ir_127=iso8859_6 iso_ir_138=iso8859_8 iso_ir_144=iso8859_5 ",
    "iso_ir_148=iso8859_9 iso_ir_157=iso8859_10 iso_ir_166=tis_620 iso_ir_199=iso8859_14 ",
    "iso_ir_226=iso8859_16 iso_ir_58=gb2312 iso_ir_6=ascii korean=euc_kr ks_c_5601=euc_kr ",
    "ks_c_5601_1987=euc_kr ks_x_1001=euc_kr ksc5601=euc_kr ksx1001=euc_kr l1=latin_1 l10=iso8859_16 ",
    "l2=iso8859_2 l3=iso8859_3 l4=iso8859_4 l5=iso8859_9 l6=iso8859_10 l7=iso8859_13 l8=iso8859_14 ",
    "l9=iso8859_15 latin=latin_1 latin1=latin_1 latin10=iso8859_16 latin2=iso8859_2 latin3=iso8859_3 ",
    "latin4=iso8859_4 latin5=iso8859_9 latin6=iso8859_10 latin7=iso8859_13 latin8=iso8859_14 ",
    "latin9=iso8859_15 maccyrillic=mac_cyrillic macintosh=mac_roman macroman=mac_roman ms932=cp932 ",
    "ms936=gbk ms949=cp949 ms950=cp950 ms_kanji=cp932 mskanji=cp932 s_jis=shift_jis ",
    "shiftjis=shift_jis sjis=shift_jis thai=iso8859_11 tis620=tis_620 tis_620_0=tis_620 ",
    "tis_620_2529_0=tis_620 tis_620_2529_1=tis_620 u16=utf_16 u32=utf_32 u8=utf_8 u_jis=euc_jp ",
    "uhc=cp949 ujis=euc_jp unicodebigunmarked=utf_16_be unicodelittleunmarked=utf_16_le us=ascii ",
    "us_ascii=ascii utf=utf_8 utf16=utf_16 utf32=utf_32 utf8=utf_8 utf8_ucs2=utf_8 utf8_ucs4=utf_8 ",
    "utf_16be=utf_16_be utf_16le=utf_16_le utf_32be=utf_32_be utf_32le=utf_32_le windows_1250=cp1250 ",
    "windows_1251=cp1251 windows_1252=cp1252 windows_1253=cp1253 windows_1254=cp1254 ",
    "windows_1255=cp1255 windows_1256=cp1256 windows_1257=cp1257 windows_1258=cp1258 ",
    "windows_31j=cp932 x_mac_japanese=shift_jis x_mac_korean=euc_kr x_mac_simp_chinese=gb2312 ",
    "x_mac_trad_chinese=big5 ",
);

const CODEC_MODULES: &str = concat!(
    "ascii latin_1 utf_8 utf_8_sig utf_16 utf_16_be utf_16_le utf_32 utf_32_be utf_32_le iso8859_2 ",
    "iso8859_3 iso8859_4 iso8859_5 iso8859_6 iso8859_7 iso8859_8 iso8859_9 iso8859_10 iso8859_11 ",
    "iso8859_13 iso8859_14 iso8859_15 iso8859_16 cp1250 cp1251 cp1252 cp1253 cp1254 cp1255 cp1256 cp1257 ",
    "cp1258 cp866 koi8_r koi8_u mac_roman mac_cyrillic gbk gb2312 gb18030 big5 cp950 big5hkscs euc_jp ",
    "iso2022_jp shift_jis euc_kr cp932 cp949 tis_620 cp874 ",
);

const CODEC_LABELS: &str = concat!(
    "utf_8=utf-8 utf_16=utf-16 utf_16_le=utf-16le utf_16_be=utf-16be utf_32=utf-32 utf_32_le=utf-32le ",
    "utf_32_be=utf-32be mac_roman=macintosh mac_cyrillic=x-mac-cyrillic cp950=big5 big5hkscs=big5-hkscs ",
    "iso2022_jp=iso-2022-jp cp932=windows-31j cp949=windows-949 cp874=windows-874 ",
    "iso8859_16=iso-8859-16 ",
);

fn artifact_text(headers: &HeaderMap, body: &[u8]) -> Result<String, DecodeError> {
    let codec = artifact_charset(headers).and_then(|label| resolve_codec(&label));
    match codec.as_deref() {
        Some("ascii") => Ok(body
            .iter()
            .map(|&byte| {
                if byte.is_ascii() {
                    char::from(byte)
                } else {
                    char::REPLACEMENT_CHARACTER
                }
            })
            .collect()),
        Some("latin_1") => Ok(body.iter().map(|&byte| char::from(byte)).collect()),
        Some("utf_8_sig") => {
            let text = body_text(&HeaderMap::new(), body)?;
            Ok(text.strip_prefix('\u{feff}').unwrap_or(&text).to_owned())
        }
        Some(module) => decode_module(module, body),
        None => body_text(&HeaderMap::new(), body),
    }
}

fn artifact_charset(headers: &HeaderMap) -> Option<String> {
    let encoding = header_encoding(headers);
    let mut values = headers.get_all(CONTENT_TYPE).iter();
    let mut joined = decode_value(values.next()?.as_bytes(), encoding);
    for value in values {
        joined.push_str(", ");
        joined.push_str(&decode_value(value.as_bytes(), encoding));
    }
    let charset = content_type_charset(&joined)?;
    if !charset.is_ascii() {
        return None;
    }
    Some(charset.to_ascii_lowercase())
}

fn content_type_charset(content_type: &str) -> Option<String> {
    let mut rest = Some(content_type);
    while let Some(remaining) = rest {
        let (segment, tail) = segment_and_tail(remaining);
        rest = tail;
        if let Some(charset) = charset_parameter(segment) {
            return Some(charset);
        }
    }
    None
}

fn segment_and_tail(rest: &str) -> (&str, Option<&str>) {
    let end = rest.match_indices(';').find_map(|(index, _)| {
        let prefix = rest.get(..index)?;
        let quotes = prefix.matches('"').count();
        let escaped = prefix.matches("\\\"").count();
        ((quotes & 1_usize) == (escaped & 1_usize)).then_some(index)
    });
    if let Some(position) = end
        && let (Some(head), Some(tail)) =
            (rest.get(..position), rest.get(position.saturating_add(1)..))
    {
        return (head, Some(tail));
    }
    (rest, None)
}

fn charset_parameter(segment: &str) -> Option<String> {
    let (raw_name, raw_value) = segment.split_once('=').unwrap_or((segment, ""));
    if !raw_name.trim().eq_ignore_ascii_case("charset") {
        return None;
    }
    Some(unquote_parameter(raw_value.trim()))
}

fn unquote_parameter(raw: &str) -> String {
    if let Some(quoted) = raw
        .strip_prefix('"')
        .and_then(|text| text.strip_suffix('"'))
    {
        return quoted.replace("\\\\", "\\").replace("\\\"", "\"");
    }
    if let Some(angle) = raw
        .strip_prefix('<')
        .and_then(|text| text.strip_suffix('>'))
    {
        return angle.to_owned();
    }
    raw.to_owned()
}

fn normalize_encoding(label: &str) -> String {
    let mut normalized = String::with_capacity(label.len());
    let mut punct = false;
    for ch in label.chars() {
        if ch.is_ascii_alphanumeric() || ch == '.' {
            if punct && !normalized.is_empty() {
                normalized.push('_');
            }
            normalized.push(ch.to_ascii_lowercase());
            punct = false;
        } else {
            punct = true;
        }
    }
    normalized
}

fn table_lookup(table: &'static str, key: &str) -> Option<&'static str> {
    table.split_whitespace().find_map(|entry| {
        let (name, value) = entry.split_once('=')?;
        (name == key).then_some(value)
    })
}

fn resolve_codec(label: &str) -> Option<String> {
    let normalized = normalize_encoding(label);
    let alias = table_lookup(CODEC_ALIASES, &normalized)
        .or_else(|| table_lookup(CODEC_ALIASES, &normalized.replace('.', "_")));
    if let Some(module) = alias {
        return Some(module.to_owned());
    }
    if normalized.contains('.')
        || !CODEC_MODULES
            .split_whitespace()
            .any(|module| module == normalized.as_str())
    {
        return None;
    }
    Some(normalized)
}

fn decode_module(module: &str, body: &[u8]) -> Result<String, DecodeError> {
    let label =
        table_lookup(CODEC_LABELS, module).map_or_else(|| module.replace('_', "-"), str::to_owned);
    let mut content_type = String::from("text/plain; charset=");
    content_type.push_str(&label);
    let Ok(value) = HeaderValue::from_bytes(content_type.as_bytes()) else {
        return body_text(&HeaderMap::new(), body);
    };
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, value);
    body_text(&headers, body)
}

#[must_use]
pub fn joined_headers(headers: &HeaderMap) -> VideoHeaders {
    let mut joined = BTreeMap::new();
    for (name, value) in text_headers::<Vec<(String, String)>>(headers) {
        match joined.entry(name) {
            Entry::Vacant(slot) => {
                slot.insert(value);
            }
            Entry::Occupied(mut slot) => {
                let current = slot.get_mut();
                current.push_str(", ");
                current.push_str(&value);
            }
        }
    }
    joined
}

pub fn extract_video_url(reply: &FalVideoReply) -> Result<String, VideoResultsError> {
    if let Some(url) = reply.video.as_ref().and_then(|video| video.url.as_deref()) {
        return Ok(url.to_owned());
    }
    error_text(reply)
        .filter(|text| !text.is_empty())
        .map_or_else(
            || Err(VideoResultsError::MissingVideoUrl),
            |detail| Err(VideoResultsError::MissingVideoUrlDetail { detail }),
        )
}
