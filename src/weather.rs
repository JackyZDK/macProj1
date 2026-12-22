//! 天气展示：通过 wttr.in 的 JSON 接口（`format=j1`）获取当前天气与未来 3 天预报。
//!
//! - 用系统 `curl` 发起请求（与项目既有"命令下发"风格一致，不引 HTTP 客户端）。
//! - 城市留空时 wttr.in 按出口 IP 自动定位；城市名按 UTF-8 逐字节百分号编码后拼进路径。
//! - 天气现象按 WWO weatherCode 映射为中文（wttr.in 的 lang=zh 对描述文本不生效）。

use serde_json::Value;

#[derive(Debug, Clone)]
pub struct Current {
    pub temp_c: String,
    pub feels_like_c: String,
    pub desc: String,
    pub humidity: String,
    pub wind: String,
    pub observed: String,
}

#[derive(Debug, Clone)]
pub struct Daily {
    pub date: String,
    pub desc: String,
    pub max_c: String,
    pub min_c: String,
    pub rain_chance: String,
}

#[derive(Debug, Clone)]
pub struct WeatherReport {
    pub location: String,
    pub current: Current,
    pub daily: Vec<Daily>,
}

/// 拉取天气（city 为空 = 按出口 IP 自动定位）。阻塞调用，界面侧应放到后台线程。
pub fn fetch(city: &str) -> Result<WeatherReport, String> {
    let city = city.trim();
    let mut url = String::from("https://wttr.in/");
    if !city.is_empty() {
        url.push_str(&url_encode(city));
    }
    url.push_str("?format=j1&lang=zh");

    let out = std::process::Command::new("curl")
        .args(["-sS", "--max-time", "15", &url])
        .output()
        .map_err(|e| format!("无法执行 curl: {}", e))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(format!("请求天气失败: {}", err.trim()));
    }
    let body = String::from_utf8_lossy(&out.stdout).to_string();
    if body.trim().is_empty() {
        return Err("天气服务无响应（请检查网络连接）".into());
    }
    parse(&body)
}

/// 解析 wttr.in `format=j1` 的 JSON 响应。
pub fn parse(body: &str) -> Result<WeatherReport, String> {
    let v: Value = serde_json::from_str(body).map_err(|_| {
        let snip: String = body.trim().chars().take(80).collect();
        format!("无法解析天气数据（城市名可能无效）：{}", snip)
    })?;

    let cc = &v["current_condition"][0];
    if cc.is_null() {
        return Err("天气数据缺少当前天气字段".into());
    }
    let code = s(&cc["weatherCode"]);
    let mut desc = code_zh(&code).to_string();
    if desc.is_empty() {
        desc = s(&cc["weatherDesc"][0]["value"]).trim().to_string();
    }
    let current = Current {
        temp_c: s(&cc["temp_C"]),
        feels_like_c: s(&cc["FeelsLikeC"]),
        desc,
        humidity: s(&cc["humidity"]),
        wind: format!(
            "{} {} km/h",
            s(&cc["winddir16Point"]),
            s(&cc["windspeedKmph"])
        ),
        observed: s(&cc["observation_time"]),
    };

    let area = &v["nearest_area"][0];
    let mut location = s(&area["areaName"][0]["value"]);
    if location.is_empty() {
        location = "自动定位".to_string();
    }

    let mut daily = Vec::new();
    if let Some(days) = v["weather"].as_array() {
        for d in days.iter().take(3) {
            // 取中午 12:00 的时段代表白天天气；缺失时退回第 5 个时段。
            let noon = d["hourly"]
                .as_array()
                .and_then(|hs| hs.iter().find(|h| h["time"] == "1200").or_else(|| hs.get(4)));
            let (day_desc, rain) = match noon {
                Some(h) => {
                    let c = s(&h["weatherCode"]);
                    let mut z = code_zh(&c).to_string();
                    if z.is_empty() {
                        z = s(&h["weatherDesc"][0]["value"]).trim().to_string();
                    }
                    (z, s(&h["chanceofrain"]))
                }
                None => (String::new(), String::new()),
            };
            daily.push(Daily {
                date: s(&d["date"]),
                desc: day_desc,
                max_c: s(&d["maxtempC"]),
                min_c: s(&d["mintempC"]),
                rain_chance: rain,
            });
        }
    }

    Ok(WeatherReport {
        location,
        current,
        daily,
    })
}

/// UTF-8 百分号编码（保留 URL 非保留字符），用于城市名拼进 URL 路径。
fn url_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.as_bytes() {
        match *b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*b as char)
            }
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

/// 取 JSON 值中的文本（字符串原样、数字转字符串）。
fn s(v: &Value) -> String {
    match v {
        Value::String(x) => x.clone(),
        Value::Number(n) => n.to_string(),
        _ => String::new(),
    }
}

/// WWO 天气代码 -> 中文描述（未知代码返回空串，由调用方回退英文描述）。
fn code_zh(code: &str) -> &'static str {
    match code {
        "113" => "晴",
        "116" => "多云",
        "119" => "阴",
        "122" => "阴天",
        "143" => "薄雾",
        "149" => "烟霾",
        "176" => "局部有雨",
        "179" => "局部有雪",
        "182" => "局部雨夹雪",
        "185" => "局部冻雨",
        "200" => "雷阵雨",
        "227" => "风吹雪",
        "230" => "暴风雪",
        "248" => "雾",
        "260" => "冻雾",
        "263" => "零星毛毛雨",
        "266" => "毛毛雨",
        "281" => "冻毛毛雨",
        "284" => "强冻毛毛雨",
        "293" => "零星小雨",
        "296" => "小雨",
        "299" => "间歇中雨",
        "302" => "中雨",
        "305" => "间歇大雨",
        "308" => "大雨",
        "311" => "冻雨",
        "314" => "冻雨",
        "317" => "冻雨",
        "320" => "雨夹雪",
        "323" => "零星小雪",
        "326" => "小雪",
        "329" => "局部中雪",
        "332" => "中雪",
        "335" => "局部大雪",
        "338" => "大雪",
        "350" => "冰粒",
        "353" => "小阵雨",
        "356" => "中阵雨",
        "359" => "大阵雨",
        "362" => "小阵雪",
        "365" => "中阵雪",
        "368" => "小阵雪",
        "371" => "大阵雪",
        "374" => "小冰粒",
        "377" => "中冰粒",
        "386" => "局部雷阵雨",
        "389" => "雷阵雨",
        "392" => "局部雷雪",
        "395" => "雷雪",
        _ => "",
    }
}
