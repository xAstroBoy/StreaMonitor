//! Models currently online, from each site's public listing. Used by the
//! live probe so it never depends on a hard-coded model name.

use serde_json::Value;
use sm_net::{HttpClient, HttpRequest};

const MAX_MODELS: usize = 30;

async fn get_json(http: &HttpClient, req: HttpRequest) -> Result<Value, String> {
    let url = req.url.clone();
    let resp = http.execute(&req.timeout(30)).await;
    if resp.is_connection_error() {
        return Err(format!("listing {url}: {}", resp.error));
    }
    if !resp.ok() {
        let body: String = resp.text().chars().take(80).filter(|c| !c.is_control()).collect();
        return Err(format!("listing {url}: HTTP {} {body}", resp.status));
    }
    resp.json().map_err(|e| format!("listing {url}: {e}"))
}

/// Value at a dotted path (`a.b.c`).
fn at<'a>(json: &'a Value, path: &str) -> Option<&'a Value> {
    path.split('.').filter(|p| !p.is_empty()).try_fold(json, |v, key| v.get(key))
}

/// String (or number) member `key` of every object in the array at `path`
/// that passes `keep`.
fn names(json: &Value, path: &str, key: &str, keep: impl Fn(&Value) -> bool) -> Result<Vec<String>, String> {
    let list = at(json, path)
        .and_then(Value::as_array)
        .ok_or_else(|| format!("listing has no array at '{path}'"))?;
    Ok(list
        .iter()
        .filter(|item| keep(item))
        .filter_map(|item| match at(item, key)? {
            Value::String(s) if !s.is_empty() => Some(s.clone()),
            Value::Number(n) => Some(n.to_string()),
            _ => None,
        })
        .take(MAX_MODELS)
        .collect())
}

fn any(_: &Value) -> bool {
    true
}

/// Usernames of models the site lists as online right now, best first.
/// `Ok(vec![])` means the listing works and is empty.
pub async fn online_models(site: &str, http: &HttpClient) -> Result<Vec<String>, String> {
    match site {
        "AmateurTV" => {
            let req = HttpRequest::get("https://www.amateur.tv/v3/readmodel/cache/onlinecamlist")
                .headers(&[("Referer", "https://amateur.tv/")]);
            let json = get_json(http, req).await?;
            names(&json, "cams", "username", |m| m.get("online").and_then(Value::as_bool) != Some(false))
        }
        "BongaCams" => {
            let req = HttpRequest::get(
                "https://bongacams.com/tools/listing_v3.php?livetab=female&online_only=true&offset=0&limit=30",
            )
            .headers(&[("X-Requested-With", "XMLHttpRequest"), ("Referer", "https://bongacams.com/")]);
            let json = get_json(http, req).await?;
            names(&json, "models", "username", |m| m.get("room").and_then(Value::as_str) == Some("public"))
        }
        "Cam4" => {
            let req = HttpRequest::get(
                "https://www.cam4.com/api/directoryCams?directoryJson=true&online=true&url=true&page=1&resultsPerPage=30",
            );
            let json = get_json(http, req).await?;
            names(&json, "users", "username", any)
        }
        "CamsCom" => {
            // Rows are arrays; `mapping` names the columns
            let req = HttpRequest::get("https://beta-api.cams.com/won/compressed/");
            let json = get_json(http, req).await?;
            let column = |name: &str| {
                at(&json, "mapping")
                    .and_then(Value::as_array)
                    .and_then(|m| m.iter().position(|c| c.as_str() == Some(name)))
                    .ok_or_else(|| format!("listing has no '{name}' column"))
            };
            let (name_col, chat_col) = (column("stream_name")?, column("chat_type")?);
            let rows = at(&json, "models").and_then(Value::as_array).ok_or("listing has no models")?;
            Ok(rows
                .iter()
                // chat_type 1 is free chat
                .filter(|row| row.get(chat_col).and_then(crate::base::jx::int_lenient) == Some(1))
                .filter_map(|row| row.get(name_col)?.as_str().filter(|s| !s.is_empty()).map(str::to_string))
                .take(MAX_MODELS)
                .collect())
        }
        "CamSoda" => {
            let req = HttpRequest::get("https://www.camsoda.com/api/v1/browse/react?p=1&perPage=30");
            let json = get_json(http, req).await?;
            names(&json, "userList", "username", any)
        }
        "Chaturbate" => {
            // Without the XHR header this redirects to the HTML front page
            let req = HttpRequest::get("https://chaturbate.com/api/ts/roomlist/room-list/?limit=30&offset=0")
                .headers(&[("X-Requested-With", "XMLHttpRequest"), ("Referer", "https://chaturbate.com/")]);
            let json = get_json(http, req).await?;
            names(&json, "rooms", "username", |m| m.get("current_show").and_then(Value::as_str) == Some("public"))
        }
        "CherryTV" => {
            // No public listing API is known; the site (API included)
            // sits behind a Cloudflare interactive challenge.
            let resp = http.get("https://www.cherry.tv/", 30).await;
            if resp.status == 403 && resp.text().contains("Just a moment") {
                return Err("cherry.tv answers with a Cloudflare interactive challenge (HTTP 403)".into());
            }
            Err(format!("no listing known for CherryTV (front page HTTP {})", resp.status))
        }
        "FanslyLive" => {
            let req = HttpRequest::get(
                "https://apiv3.fansly.com/api/v1/contentdiscovery/livesuggestions?limit=30&offset=0&ngsw-bypass=true",
            )
            .headers(&[("Referer", "https://fansly.com/"), ("Origin", "https://fansly.com")]);
            let json = get_json(http, req).await?;
            names(&json, "response.accounts", "username", any)
        }
        "Flirt4Free" => {
            let resp = http.get("https://www.flirt4free.com/?tpl=index2&model=json", 30).await;
            if !resp.ok() {
                return Err(format!("listing: HTTP {} {}", resp.status, resp.error));
            }
            let models = crate::flirt4free::index_models(&resp.text())
                .map_err(|e| format!("listing: {e}"))?
                .ok_or("listing has no model index")?;
            names(&models, "", "model_seo_name", |m| m.get("room_status_char").and_then(Value::as_str) == Some("O"))
        }
        "ManyVids" => {
            // The live API host is served with a certificate for
            // *.manyvids.com, which does not cover roompool.live.manyvids.com.
            let resp = http.get("https://roompool.live.manyvids.com/roompool/x?private=false", 20).await;
            if resp.is_connection_error() {
                return Err(format!("roompool.live.manyvids.com is unreachable: {}", resp.error));
            }
            Err(format!("no listing known for ManyVids (roompool HTTP {})", resp.status))
        }
        "MyFreeCams" => {
            let req = HttpRequest::get("https://api-edge.myfreecams.com/modelExplorer/tags?limit=30&selection=public");
            let json = get_json(http, req).await?;
            names(&json, "result.data", "username", any)
        }
        "DreamCam" | "DreamCamVR" => {
            let stream_type = if site == "DreamCamVR" { "video3D" } else { "video2D" };
            let req = HttpRequest::get(format!(
                "https://bss.dreamcamtrue.com/api/clients/v1/broadcasts?partnerId=dreamcam_oauth2&limit=30&offset=0&show-offline=false&tag-categories=girls&stream-types={stream_type}&include-tags=false&include-tip-menu=false"
            ));
            let json = get_json(http, req).await?;
            names(&json, "pageItems", "modelNickname", |m| {
                m.get("broadcastStatus").and_then(Value::as_str) == Some("public")
            })
        }
        "SexChatHU" => {
            let json = get_json(http, HttpRequest::get("https://sexchat.hu/ajax/api/roomList/babes")).await?;
            names(&json, "", "screenname", |m| {
                m.get("onlinestatus").and_then(Value::as_str).is_some_and(|s| s.eq_ignore_ascii_case("free"))
            })
        }
        "StreaMate" => {
            let req = HttpRequest::get(
                "https://member.naiadsystems.com/search/v3/performers?domain=streamate.com&from=0&size=30&filters=gender:f;online:true&genderSetting=f",
            )
            // The search API rejects requests without platform and tracking ids
            .headers(&[
                ("Referer", "https://streamate.com/"),
                ("platform", "SCP"),
                ("smtid", "ffffffff-ffff-ffff-ffff-ffffffffffffG0000000000000"),
                ("smeid", "ffffffff-ffff-ffff-ffff-ffffffffffffG0000000000000"),
                ("smvid", "ffffffff-ffff-ffff-ffff-ffffffffffffG0000000000000"),
            ]);
            let json = get_json(http, req).await?;
            names(&json, "performers", "nickname", |m| m.get("online").and_then(Value::as_bool) != Some(false))
        }
        "StripChat" | "StripChatVR" => {
            let vr = if site == "StripChatVR" { "&filterGroupTags=%5B%5B%22autoTagVr%22%5D%5D" } else { "" };
            let req = HttpRequest::get(format!(
                "https://stripchat.com/api/front/models?limit=30&offset=0&primaryTag=girls&sortBy=stripRanking{vr}"
            ))
            .headers(&[("Referer", "https://stripchat.com/")]);
            let json = get_json(http, req).await?;
            names(&json, "models", "username", |m| m.get("status").and_then(Value::as_str) == Some("public"))
        }
        "XLoveCam" => {
            let req = HttpRequest::post(
                "https://www.xlovecam.com/hu/performerAction/onlineList",
                "config%5Bnickname%5D=&config%5Bfavorite%5D=0&config%5Brecent%5D=0&config%5Bvip%5D=0\
                 &config%5Bsort%5D%5Bid%5D=35&offset%5Bfrom%5D=0&offset%5Blength%5D=35&origin=filter-chg&stat=0",
                "application/x-www-form-urlencoded",
            );
            let json = get_json(http, req).await?;
            let list = json.get("content").filter(|c| c.is_object()).unwrap_or(&json);
            names(list, "performerList", "nickname", any)
        }
        other => Err(format!("no listing known for {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn name_extraction() {
        let json = json!({"body": {"cams": [
            {"user": {"username": "a"}, "live": true},
            {"user": {"username": ""}, "live": true},
            {"user": {"username": "c"}, "live": false},
            {"id": 7}
        ]}});
        assert_eq!(names(&json, "body.cams", "user.username", any).unwrap(), ["a", "c"]);
        let live = |m: &Value| m.get("live").and_then(Value::as_bool) == Some(true);
        assert_eq!(names(&json, "body.cams", "user.username", live).unwrap(), ["a"]);
        assert_eq!(names(&json["body"]["cams"], "", "id", any).unwrap(), ["7"]);
        assert!(names(&json, "body.nope", "x", any).is_err());
    }
}
