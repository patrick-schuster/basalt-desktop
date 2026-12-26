use super::*;
use crate::state::number;
const STEPS: [(&str, &str); 4] =
    [("conv", "Conversation"), ("struct", "Structured JSON"), ("prose", "Prose"), ("prefill", "Prefill (16K)")];
/// The GPUs `model` runs on, as rows of the hardware list; the whole list when the server does not say which. The engine names its
/// own by PCI address, a pool has one GPU for each replica, and a model's gpu_ids are nvidia-smi's numbers, as the list's are.
fn model_gpus<'a>(m: &'a V, model: &str) -> Vec<&'a V> {
    let all = list(&m["hardware_static"]["gpus"]);
    let bus = |s: &str| s.split([':', '.']).map(|x| u32::from_str_radix(x, 16).ok()).collect::<V>();
    let shown = !model.is_empty() && m["engine"]["model"] == model;
    let own = text(&m["engine"]["gpus"]);
    let pool = if shown { list(&m["replicas"]) } else { &[] };
    let by_bus = shown && pool.is_empty() && !own.is_empty() && all.iter().all(|g| !text(&g["bus"]).is_empty());
    let mut want: Vec<V> = if by_bus {
        own.split(',').map(bus).collect()
    } else if !pool.is_empty() {
        pool.iter().map(|r| r["gpu"].clone()).collect()
    } else {
        let row = list(&m["models"]).iter().find(|x| x["id"] == model);
        row.map(|x| list(&x["basalt"]["gpu_ids"]).to_vec()).unwrap_or_default()
    };
    want.sort_by_key(V::to_string);
    want.dedup();
    let key = |g: &V| if by_bus { bus(text(&g["bus"])) } else { g["index"].clone() };
    let used: Vec<&V> = all.iter().filter(|g| want.contains(&key(g))).collect();
    if !want.is_empty() && used.len() == want.len() { used } else { all.iter().collect() }
}
pub fn plan(m: &V) -> V {
    let hw = &m["hardware_static"];
    let model = list(&m["models"])
        .iter()
        .find(|x| x["status"]["value"] == "loaded" && x["asleep"] != true)
        .map(|x| text(&x["id"]))
        .unwrap_or_default();
    let gpu = model_gpus(m, model)
        .iter()
        .map(|g| text(&g["name"]).trim_start_matches("NVIDIA ").trim_start_matches("GeForce "))
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" + ");
    let cpu = text(&hw["cpu_name"]).replace("(R)", "").replace("(TM)", "");
    let trim = regex::Regex::new(r"(?i)\s+(\d+-Core Processor|CPU\s+@.*|Processor)$").unwrap();
    let mut cpu = trim.replace(&cpu, "").split_whitespace().collect::<Vec<_>>().join(" ");
    let ram = number(&m["hardware"]["ram_total"]);
    if ram > 0. {
        if !cpu.is_empty() {
            cpu.push_str("  /  ")
        }
        cpu.push_str(&format!("{:.0} GB RAM", ram / 1073741824.));
    }
    let e = &m["engine"];
    let mut build = text(&e["version"]).to_owned();
    if !build.is_empty() && !build.starts_with('v') {
        build.insert(0, 'v');
    }
    let commit = text(&e["commit"]);
    if !matches!(commit, "" | "unknown") {
        if !build.is_empty() {
            build.push_str(" · ")
        }
        build.push_str(commit)
    }
    let live = &m["live"];
    let busy = matches!(text(&live["state"]), "reading" | "generating" | "loading")
        || number(&live["queued"]) > 0.
        || number(&live["slots"]["active"]) > 0.;
    json!({"model":model,"ready":!model.is_empty()&&live["state"]!="asleep","busy":busy,"gpu":gpu,"cpu":cpu,"build":build,"steps":STEPS.map(|(id,label)|json!({"id":id,"label":label}))})
}
fn filler() -> String {
    use std::fmt::Write;
    let syllables = [
        "ba", "ko", "ne", "tri", "su", "mx", "dh", "ra", "qu", "li", "vo", "ze", "pro", "net", "sync", "dat", "mon",
        "gw", "ssl", "rpc", "ftp", "smt", "ldap", "ntp", "x11",
    ];
    let words = [
        "service", "gateway", "remote", "control", "protocol", "server", "agent", "daemon", "transfer", "session",
        "monitor", "relay", "name", "mail", "port", "bridge", "access", "message", "registry", "channel",
    ];
    let mut a = 20260910u32;
    let mut pick = |n: usize| {
        a = a.wrapping_add(0x6D2B79F5);
        let t = (a ^ (a >> 15)).wrapping_mul(1 | a);
        let t = t.wrapping_add((t ^ (t >> 7)).wrapping_mul(61 | t)) ^ t;
        (((t ^ (t >> 14)) as u64 * n as u64) >> 32) as usize
    };
    let mut out = String::with_capacity(32800);
    while out.len() < 32700 {
        for _ in 0..3 + pick(3) {
            out.push_str(syllables[pick(syllables.len())]);
        }
        let port = 1 + pick(65535);
        let proto = ["tcp", "udp"][pick(2)];
        write!(out, "\t\t{port}/{proto}\t\t# {}", words[pick(words.len())]).unwrap();
        if pick(2) == 0 {
            out.push(' ');
            out.push_str(words[pick(words.len())]);
        }
        out.push('\n');
    }
    out.truncate(32700);
    out
}
fn body(id: &str, model: &str) -> Result<V> {
    let (prompt,max,temp)=match id{
        "conv"=>("Explain how a B-tree differs from an LSM tree, with a worked example of each. About 600 words.".to_owned(),1200,0.6),
        "struct"=>(r#"Output a JSON array of 200 objects, no prose, no fence. Keys in order: "id" (1..200), "name" ("item_"+id), "category" (cycle alpha,beta,gamma,delta), "value" (id*7), "active" (true if id even), "tags" (["t1","t2"]). Start with [ end with ]."#.to_owned(),8192,0.),
        "prose"=>("Write an essay on the Odyssey.".to_owned(),1200,0.6),
        "prefill"=>(format!("Document {}:\n{}\n\nIn one sentence, what is this document?",chrono::Utc::now().timestamp_millis(),filler()),32,0.),
        _=>bail!("Unknown benchmark fixture.")
    };
    Ok(
        json!({"model":model,"messages":[{"role":"user","content":prompt}],"max_tokens":max,"temperature":temp,"chat_template_kwargs":{"enable_thinking":false}}),
    )
}
fn measurement(id: &str, r: &V, secs: f64) -> Result<V> {
    let t = &r["timings"];
    let u = &r["usage"];
    let n = number(&t["predicted_n"]);
    let n = if n > 0. { n } else { number(&u["completion_tokens"]) };
    let prompt = number(&t["prompt_n"]);
    let prompt = if prompt > 0. { prompt } else { number(&u["prompt_tokens"]) };
    ensure!(n > 0. || prompt > 0., "The engine answered with no tokens.");
    let (decode, read) = (number(&t["predicted_per_second"]), number(&t["prompt_per_second"]));
    let est = decode <= 0. || read <= 0.;
    let (tokens, speed) = if id == "prefill" { (prompt, read) } else { (n, decode) };
    let mut row = json!({"n":tokens as u64,"tps":if speed>0.{speed}else{tokens/secs.max(0.000001)},"est":est});
    let drafts = number(&t["draft_n"]);
    let accepted = number(&t["draft_n_accepted"]);
    if id != "prefill" && drafts > 0. && n > accepted {
        row["acc"] = json!(100. * accepted / drafts);
        row["len"] = json!(n / (n - accepted));
    }
    Ok(row)
}
pub async fn step(remote: &Remote, args: &V) -> Result<V> {
    let id = text(&args[0]);
    let payload = body(id, text(&args[1]))?;
    let start = std::time::Instant::now();
    let r = remote.call("POST", "/v1/chat/completions", &payload).await?;
    measurement(id, &r, start.elapsed().as_secs_f64())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn the_card_names_the_gpus_of_its_model() {
        let hw = json!([{"index":0,"name":"NVIDIA GeForce RTX 5090","bus":"0000:01:00.0"},
            {"index":1,"name":"NVIDIA GeForce RTX 5060 Ti","bus":"0000:0A:00.0"}]);
        let gpu = |basalt: V, engine: V, replicas: V| {
            let models = json!([{"id":"other","status":{"value":"unloaded"},"basalt":{"gpu_ids":[0]}},
                {"id":"m","status":{"value":"loaded"},"basalt":basalt}]);
            let m = json!({"hardware_static":{"gpus":hw},"models":models,"engine":engine,"replicas":replicas});
            text(&plan(&m)["gpu"]).to_owned()
        };
        let both = "RTX 5090 + RTX 5060 Ti";
        for (ids, want) in [
            (json!([0]), "RTX 5090"),
            (json!([1]), "RTX 5060 Ti"),
            (json!([0, 1]), both),
            (json!([1, 0]), both),
            (json!([0, 7]), both),
            (V::Null, both),
        ] {
            assert_eq!(gpu(json!({"gpu_ids":ids}), V::Null, V::Null), want);
            // Another model's engine says nothing of this one.
            let other = json!({"model":"other","gpus":"0000:01:00.0"});
            assert_eq!(gpu(json!({"gpu_ids":ids}), other, V::Null), want);
        }
        // The engine's own PCI addresses decide, unless one is not on the list; a pool runs on every replica's GPU.
        let own = |bus: &str| gpu(json!({"gpu_ids":[0]}), json!({"model":"m","gpus":bus}), V::Null);
        assert_eq!(own("00000000:0a:00.0"), "RTX 5060 Ti");
        assert_eq!(own("0000:0a:00.0,0000:01:00.0"), both);
        assert_eq!(own("0000:05:00.0"), both);
        let engine = json!({"model":"m","gpus":"0000:01:00.0"});
        assert_eq!(gpu(json!({"gpu_ids":[0]}), engine, json!([{"gpu":0},{"gpu":1}])), both);
    }
    #[test]
    fn dashboard_inputs_and_rates() {
        use sha2::{Digest, Sha256};
        assert_eq!(
            hex::encode(Sha256::digest(filler())),
            "ce2ee52182e24b6a7297421ba346f74c7f40194f36ac7e016ecbadac2811cef3"
        );
        assert_eq!(body("struct", "demo").unwrap()["max_tokens"], 8192);
        let row = measurement("conv", &json!({"usage":{"completion_tokens":100}}), 2.).unwrap();
        assert_eq!(row["tps"], 50.);
        assert_eq!(row["est"], true);
        assert!(measurement("conv", &json!({}), 1.).is_err());
    }
}
