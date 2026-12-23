//! One browser session on a real engine that a plugin announces.
//!
//! SHENKO_TEST_BROWSER_ENGINE_FILE=/path/browser-engine.json \
//!   cargo test -p shenko-exec-host --test browser_engine_plugin -- --ignored --nocapture

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context as _, Result, ensure};
use shenko_exec_host::browser::{
    ActionReport, ActionRequest, BrowserProvider, ControlOp, ControlRequest, IdentityOp, IdentityRequest,
    ObserveOptions, PageAction, RequestedMode, SessionFacts, SessionRequest,
};
use shenko_store::Store;
use shenko_types::{ids::EntityId, object::Digest};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

const PAGE: &str = r#"<!doctype html><html lang="zh"><meta charset="utf-8"><title>测试页</title>
<h1>你好，噗噗</h1><form><label for="name">名字</label><input id="name"><textarea id="more"></textarea></form>
<button id="go" onclick="document.title = document.getElementById('name').value; document.cookie = 'seen=yes; max-age=86400'; localStorage.setItem('kept', '是')">提交</button>
<button id="ask" onclick="document.getElementById('more').value = String(confirm('真的吗？'))">确认</button>
<a href="/second">第二页</a><div style="height:3000px"></div></html>"#;

/// `/slow` holds one picture back, so that page never finishes loading.
async fn serve(listener: tokio::net::TcpListener) {
    while let Ok((mut stream, _)) = listener.accept().await {
        tokio::spawn(async move {
            let mut request = vec![0; 4096];
            let read = stream.read(&mut request).await.unwrap_or(0);
            let path = String::from_utf8_lossy(&request[..read]).split(' ').nth(1).unwrap_or("/").to_owned();
            let body = match path.as_str() {
                "/never.png" => return tokio::time::sleep(std::time::Duration::from_secs(600)).await,
                "/slow" => "<title>slow</title><p>usable<img src=/never.png>".to_owned(),
                "/second" => "<title>second</title><p>另一页".to_owned(),
                _ => PAGE.to_owned(),
            };
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(format!("{head}{body}").as_bytes()).await;
        });
    }
}

struct Run {
    provider: BrowserProvider,
    caller: EntityId,
}

impl Run {
    fn new(root: &Path, engine_file: PathBuf) -> Result<Self> {
        let store = Arc::new(Store::open(root.join("shenko.db"), root.join("cas"))?);
        let provider = BrowserProvider::new(store, root.join("browser"))
            .with_engine_files(Box::new(move || Ok(vec![engine_file.clone()])));
        Ok(Self { provider, caller: EntityId::new() })
    }

    async fn open(&self, mode: RequestedMode, url: &str) -> Result<SessionFacts> {
        let request = SessionRequest {
            mode: Some(mode), engine: None, profile_id: Some("test".into()), url: Some(url.into()), group: None,
        };
        self.provider.open_session(request, self.caller, "test").await
    }

    async fn act(&self, session_id: EntityId, actions: Vec<PageAction>) -> Result<ActionReport> {
        let page = self.provider.observe(session_id, None, ObserveOptions::default()).await?;
        let control = ControlRequest { session_id, op: ControlOp::Acquire, role: None, lease_token: None };
        let lease_token = self.provider.control(control, self.caller).await?.lease_token.context("no lease")?;
        let request = ActionRequest { session_id, tab_id: None, observation_id: page.observation_id, lease_token, actions };
        let report = self.provider.act(request, self.caller).await?;
        for receipt in &report.receipts {
            println!("{} {} {} {:?} {:?}", receipt.kind, receipt.transport, receipt.effect, receipt.detail, receipt.observed_effect);
        }
        println!("notices {:?}", report.notices);
        Ok(report)
    }

    async fn state(&self, op: IdentityOp, session_id: EntityId, state: Option<serde_json::Value>) -> Result<serde_json::Value> {
        let request = IdentityRequest {
            op, profile_id: None, engine: None, session_id: Some(session_id), tab_id: None, state,
        };
        Ok(serde_json::to_value(self.provider.identity_op(request, self.caller, "test").await?.storage_state)?)
    }
}

fn click(selector: &str) -> PageAction {
    PageAction::Click { selector: Some(selector.into()), text: None }
}

fn evaluate(script: &str) -> PageAction {
    PageAction::Evaluate { script: script.into() }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a browser: SHENKO_TEST_BROWSER_ENGINE_FILE names the engine file of a plugin"]
async fn an_announced_engine_drives_a_page() -> Result<()> {
    let engine_file = PathBuf::from(std::env::var("SHENKO_TEST_BROWSER_ENGINE_FILE")?);
    let root = std::env::temp_dir().join(format!("shenko-browser-engine-{}", EntityId::new()));
    std::fs::create_dir_all(&root)?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    tokio::spawn(serve(listener));

    let run = Run::new(&root, engine_file.clone())?;
    let opened = run.open(RequestedMode::Auto, &base).await?;
    println!("{opened:?}");
    ensure!(opened.engine_family == "firefox" && opened.protocol == "bidi" && opened.engine_version != "unknown");
    let id = opened.session_id;

    let page = run.provider.observe(id, None, ObserveOptions { screenshot: true, accessibility: true }).await?;
    ensure!(page.title == "测试页" && page.text.contains("你好，噗噗") && page.links.len() == 1, "{page:?}");
    let digest = page.screenshot_digest.with_context(|| format!("no screenshot: {:?}", page.screenshot_note))?;
    let picture = run.provider.store().cas.read_object(&Digest(digest))?;
    ensure!(picture.starts_with(b"\x89PNG"));
    if let Ok(path) = std::env::var("SHENKO_TEST_SCREENSHOT") {
        std::fs::write(path, &picture)?;
    }

    // Typed text goes through the engine's keyboard, one character after another.
    let typed = "你好 world，噗噗！";
    let report = run.act(id, vec![
        evaluate("document.getElementById('name').focus()"),
        PageAction::Type { text: typed.into() },
        evaluate("document.getElementById('name').value"),
        PageAction::Press { key: "Tab".into() },
        evaluate("document.activeElement.id"),
        click("#go"),
        PageAction::Scroll { dy: 600.0 },
        PageAction::WaitFor { selector: "#go".into(), timeout_ms: None },
        evaluate("new Promise((done) => setTimeout(() => done(String(scrollY > 0)), 500))"),
        evaluate("missing.name"),
        PageAction::Screenshot,
    ]).await?;
    let seen = |index: usize| report.receipts[index].observed_effect.as_deref().unwrap_or_default();
    ensure!(seen(2) == typed, "typed {:?}", seen(2));
    ensure!(seen(4) == "more" && seen(8) == "true" && seen(10).starts_with("blake3:"));
    ensure!(report.receipts[9].detail.as_deref().is_some_and(|text| text.contains("missing is not defined")));
    let after = report.after.context("no page after the batch")?;
    ensure!(after.title == typed, "title {:?}", after.title);

    // A dialog that nobody answers would block the page.
    let report = run.act(id, vec![click("#ask"), evaluate("document.getElementById('more').value")]).await?;
    ensure!(report.receipts[1].observed_effect.as_deref() == Some("false"), "{report:?}");
    ensure!(report.notices.iter().any(|notice| notice.contains("真的吗？")), "{:?}", report.notices);

    let named = ["Enter", "Tab", "Escape", "Backspace", "Delete", "ArrowUp", "ArrowDown", "ArrowLeft", "ArrowRight", "PageUp", "PageDown", "Home", "End"];
    let mut actions = vec![evaluate("window.keys = []; addEventListener('keydown', (event) => { keys.push(event.key); event.preventDefault() }, true)")];
    actions.extend(named.map(|key| PageAction::Press { key: key.into() }));
    actions.push(evaluate("keys.join()"));
    let report = run.act(id, actions).await?;
    ensure!(report.receipts[named.len() + 1].observed_effect.as_deref() == Some(named.join(",").as_str()), "{report:?}");

    let state = run.state(IdentityOp::ExportState, id, None).await?;
    println!("{state}");
    ensure!(state["cookies"][0]["name"] == "seen" && state["cookies"][0]["value"] == "yes" && state["local_storage"]["kept"] == "是");
    run.act(id, vec![evaluate("document.cookie = 'seen=; max-age=0'")]).await?;
    run.state(IdentityOp::ImportState, id, Some(state)).await?;
    let report = run.act(id, vec![
        evaluate("document.cookie"),
        PageAction::Navigate { url: "http://127.0.0.1:1/".into() },
        PageAction::Navigate { url: format!("{base}/slow") },
        evaluate("document.title"),
        PageAction::Navigate { url: format!("{base}/second") },
    ]).await?;
    ensure!(report.receipts[0].observed_effect.as_deref() == Some("seen=yes"), "{report:?}");
    ensure!(report.receipts[1].effect == "none", "{report:?}");
    ensure!(report.receipts[3].observed_effect.as_deref() == Some("slow"), "{report:?}");
    ensure!(report.after.is_some_and(|page| page.title == "second" && page.text.contains("另一页")));
    println!("{:?}", run.provider.close_session(id).await?.notes);

    // After a rollback an older engine opens the profile a newer one wrote.
    let compatibility = root.join("browser/profiles/test/compatibility.ini");
    let written = std::fs::read_to_string(&compatibility)?;
    let newer = written.lines()
        .map(|line| if line.starts_with("LastVersion=") { "LastVersion=999.0_20991231000000/20991231000000" } else { line })
        .collect::<Vec<_>>().join("\n");
    std::fs::write(&compatibility, newer)?;
    let run = Run::new(&root, engine_file)?;
    let opened = run.open(RequestedMode::Headless, &base).await?;
    let report = run.act(opened.session_id, vec![evaluate("document.cookie + localStorage.getItem('kept')")]).await?;
    ensure!(report.receipts[0].observed_effect.as_deref() == Some("seen=yes是"), "{report:?}");
    run.provider.close_session(opened.session_id).await?;
    std::fs::remove_dir_all(root)?;
    Ok(())
}
