//! tmux seat adapter — the "existing foreground TUI" path.
//!
//! This adapter observes an already running tmux pane and answers what it
//! sees. It is deliberately the *compatibility* path: it reconstructs the
//! screen from `tmux capture-pane -p -e` (which keeps the escape sequences
//! that carry foreground/background/reverse attributes) and infers a
//! question from that screen.
//!
//! What it will not do:
//!
//! * It will not pick an option by position. A selected option is reported
//!   only when the screen actually marked it — by a preserved highlight
//!   attribute, or by the cursor glyph the TUI drew in front of it.
//! * It will not send a bare `y`/`n` to an unidentified prompt. A yes/no
//!   keystroke is only sent when the observed prompt really was a yes/no
//!   prompt and the decision was an allow/deny.
//! * It will not claim the answer was applied. tmux offers no atomic
//!   "check the question and type the answer" operation, so a write proves
//!   transport only; the remaining race with an interleaved human is
//!   reported, not hidden.

use crate::{
    seat::{
        AnswerConfirmation, AnswerTransport, Confidence, PreflightRefusalKind, ProcessIdentity,
        QuestionKind, QuestionSourceKind, SeatAdapter, SeatAdapterId, SeatAnswer, SeatEffectPlan,
        SeatHandle, SeatObservation, SeatOption, SeatPreflight, SeatQuestionCandidate,
        SeatResponse, SeatWriteFence, inferred_question_id, question_fingerprint,
    },
    ssh_exec::{
        ExecFailure, ExecResult, SeatKind, SeatRefusal, TmuxPane, TmuxSeat, TmuxSocket,
        is_shell_or_wrapper,
    },
    terminal::{ScreenGrid, TerminalMode, TerminalScreen},
};
use anyhow::{Result, ensure};
use async_trait::async_trait;
use shenko_store::{RemoteTmuxIdentity, SeatCapability, SeatLocation, TmuxProcessIdentity};
use std::sync::atomic::{AtomicU64, Ordering};

/// Adapter version bound into durable seat records.
pub const TMUX_ADAPTER_VERSION: &str = "tmux-capture-v1";

/// Markers a TUI draws in front of the option it currently has selected.
/// Includes Unicode chevrons/arrows and Nerd Font `nf-fa-chevron_right` (`\u{f054}`)
/// rendered by OMP 19.x interactive dialogs.
const CURSOR_MARKERS: &[&str] = &["❯", "›", "➤", "▶", "▸", "→", "\u{f054}"];

/// Resolved identity of an existing live tmux pane ready for durable binding.
#[derive(Debug, Clone)]
pub struct ResolvedTmuxPane {
    pub pane: TmuxPane,
    pub handle: SeatHandle,
    pub location: SeatLocation,
    pub observed_agent_kind: Option<SeatKind>,
    pub processes: Vec<String>,
}

/// A tmux pane adapter bound to one host (local, or an SSH target).
pub struct TmuxSeatAdapter {
    seat: TmuxSeat,
    local: bool,
    observation_seq: AtomicU64,
}

impl TmuxSeatAdapter {
    pub fn local() -> Self {
        Self {
            seat: TmuxSeat::local(),
            local: true,
            observation_seq: AtomicU64::new(0),
        }
    }

    pub fn local_socket(socket: TmuxSocket) -> Result<Self> {
        Ok(Self {
            seat: TmuxSeat::local_socket(socket)?,
            local: true,
            observation_seq: AtomicU64::new(0),
        })
    }

    pub fn remote(target: crate::SshTarget) -> Self {
        Self {
            seat: TmuxSeat::remote(target),
            local: false,
            observation_seq: AtomicU64::new(0),
        }
    }

    pub fn remote_socket(target: crate::SshTarget, socket: TmuxSocket) -> Result<Self> {
        Ok(Self {
            seat: TmuxSeat::remote_socket(target, socket)?,
            local: false,
            observation_seq: AtomicU64::new(0),
        })
    }

    pub fn seat(&self) -> &TmuxSeat {
        &self.seat
    }

    pub fn socket(&self) -> &TmuxSocket {
        self.seat.socket()
    }
}

impl TmuxSeatAdapter {
    /// Resolve an existing tmux pane target (`%pane_id` or `session:window.pane`)
    /// to its verified live handle, durable `SeatLocation::Tmux`, and foreground
    /// process classification.
    ///
    /// Dead panes and bare shells are refused so an idle shell is never
    /// mistakenly bound as a live coding-agent seat. Even when the foreground
    /// process is `claude` or `omp`, the returned handle ALWAYS declares
    /// `SeatAdapterId::Tmux` (`tmux_tui` control mode), never `claude_sdk` or
    /// `omp_rpc`.
    pub async fn resolve_handle(&self, target: &str) -> Result<ResolvedTmuxPane> {
        let pane = self.seat.resolve_pane(target).await?;
        ensure!(!pane.dead, SeatRefusal::PaneDead);
        let (processes, observed_agent_kind) = self.seat.inspect_pane_foreground(&pane).await?;
        ensure!(
            observed_agent_kind.is_some(),
            "tmux pane {} ({}) foreground is a shell/wrapper, not an active coding-agent TUI",
            pane.pane_id,
            pane.current_command
        );
        let host = self.seat.host_label();
        let (pane, local_identity, remote_identity, start_token) = if self.local {
            let (verified_pane, identity) = self.seat.local_pane_identity(&pane.pane_id).await?;
            ensure!(
                verified_pane.pane_pid == pane.pane_pid
                    && verified_pane.current_command == pane.current_command
                    && verified_pane.cwd == pane.cwd,
                "local tmux occupant changed during pane resolution"
            );
            let token = serde_json::to_string(&identity)?;
            (verified_pane, Some(identity), None, Some(token))
        } else {
            let (verified_pane, identity) = self.seat.remote_pane_identity(&pane.pane_id).await?;
            ensure!(verified_pane.pane_pid == pane.pane_pid
                && verified_pane.current_command == pane.current_command
                && verified_pane.cwd == pane.cwd,
                "remote tmux occupant changed during pane resolution");
            let token = serde_json::to_string(&identity)?;
            (verified_pane, None, Some(Box::new(identity)), Some(token))
        };
        let handle = SeatHandle {
            location_id: pane.pane_id.clone(),
            adapter: SeatAdapterId::Tmux,
            adapter_version: TMUX_ADAPTER_VERSION.into(),
            host: host.clone(),
            cwd: Some(pane.cwd.clone()),
            remote_session_id: None,
            current_command: Some(pane.current_command.clone()),
            process_identity: Some(ProcessIdentity {
                pid: Some(pane.pane_pid),
                start_token,
                executable: Some(pane.current_command.clone()),
            }),
        };
        let location = SeatLocation::Tmux {
            host,
            session: pane.session.clone(),
            window: pane.window,
            pane: pane.pane,
            pane_id: pane.pane_id.clone(),
            cwd: pane.cwd.clone(),
            current_command: pane.current_command.clone(),
            local_identity,
            remote_identity,
        };
        Ok(ResolvedTmuxPane {
            pane,
            handle,
            location,
            observed_agent_kind,
            processes,
        })
    }

    /// Prepare durable facts for an already selected local handle, without
    /// Store mutation, lease acquisition, registration or terminal input.
    pub async fn local_location(&self, handle: &SeatHandle) -> Result<SeatLocation> {
        ensure!(self.local, "local locator requires the local tmux adapter");
        let expected = local_handle_identity(handle)?;
        let (pane, identity) = self.seat.local_pane_identity(&handle.location_id).await?;
        ensure!(identity == expected, "local tmux occupant changed after selection");
        ensure!(handle.current_command.as_deref() == Some(pane.current_command.as_str())
            && handle.cwd.as_deref() == Some(pane.cwd.as_str()),
            "local tmux command or cwd changed after selection");
        Ok(SeatLocation::Tmux {
            host: "local".into(), session: pane.session, window: pane.window,
            pane: pane.pane, pane_id: pane.pane_id, cwd: pane.cwd,
            current_command: pane.current_command, local_identity: Some(identity),
            remote_identity: None,
        })
    }

    async fn check_handle(&self, handle: &SeatHandle) -> Result<bool> {
        ensure!(handle.host == self.seat.host_label(), "tmux SSH target changed");
        let (pane, matches) = if self.local {
            let expected = local_handle_identity(handle)?;
            let (pane, identity) = self.seat.local_pane_identity(&handle.location_id).await?;
            (pane, identity == expected)
        } else {
            let expected = remote_handle_identity(handle)?;
            ensure!(self.seat.remote_trust_digest()? == expected.known_hosts_digest,
                "remote tmux SSH trust changed");
            let (pane, identity) = self.seat.remote_pane_identity(&handle.location_id).await?;
            (pane, identity == expected)
        };
        Ok(!pane.dead && matches
            && pane.pane_id == handle.location_id
            && handle.current_command.as_deref() == Some(pane.current_command.as_str())
            && handle.cwd.as_deref() == Some(pane.cwd.as_str()))
    }
}

/// tmux uses the existing start-token slot for the original typed identity.
pub(crate) fn local_handle_identity(handle: &SeatHandle) -> Result<TmuxProcessIdentity> {
    ensure!(handle.adapter == SeatAdapterId::Tmux && handle.host == "local",
        "handle is not a local tmux observation");
    let process = handle.process_identity.as_ref()
        .ok_or_else(|| anyhow::anyhow!("local tmux process identity unavailable"))?;
    let identity: TmuxProcessIdentity = serde_json::from_str(process.start_token.as_deref()
        .ok_or_else(|| anyhow::anyhow!("local tmux incarnation token unavailable"))?)?;
    identity.validate()?;
    ensure!(process.pid == Some(identity.pane_pid), "local tmux pid/token mismatch");
    Ok(identity)
}

pub(crate) fn remote_handle_identity(handle: &SeatHandle) -> Result<RemoteTmuxIdentity> {
    ensure!(handle.adapter == SeatAdapterId::Tmux && handle.host != "local",
        "handle is not a remote tmux observation");
    let process = handle.process_identity.as_ref()
        .ok_or_else(|| anyhow::anyhow!("remote tmux process identity unavailable"))?;
    let identity: RemoteTmuxIdentity = serde_json::from_str(process.start_token.as_deref()
        .ok_or_else(|| anyhow::anyhow!("original remote tmux incarnation token unavailable"))?)?;
    identity.validate()?;
    ensure!(identity.foreground.is_some(), "original remote foreground identity unavailable");
    ensure!(process.pid == Some(identity.process.pane_pid), "remote tmux pid/token mismatch");
    Ok(identity)
}

#[cfg(test)]
mod local_identity_tests {
    use super::*;

    #[test]
    fn local_handle_requires_complete_original_token_and_matching_pid() -> Result<()> {
        let identity = TmuxProcessIdentity { boot_id: "boot-a".into(), pane_pid: 41,
            pane_start_ticks: 123, server_pid: 20, server_start_ticks: 80,
            socket_path: "/owned/tmux.sock".into() };
        let mut handle = SeatHandle {
            location_id: "%4".into(), adapter: SeatAdapterId::Tmux,
            adapter_version: TMUX_ADAPTER_VERSION.into(), host: "local".into(),
            cwd: Some("/project".into()), remote_session_id: None,
            current_command: Some("omp".into()), process_identity: Some(ProcessIdentity {
                pid: Some(41), start_token: Some(serde_json::to_string(&identity)?),
                executable: Some("omp".into()),
            }),
        };
        assert_eq!(local_handle_identity(&handle)?, identity);
        handle.process_identity.as_mut().unwrap().pid = Some(42);
        assert!(local_handle_identity(&handle).is_err());
        handle.process_identity.as_mut().unwrap().pid = Some(41);
        handle.process_identity.as_mut().unwrap().start_token = None;
        assert!(local_handle_identity(&handle).is_err());
        handle.process_identity.as_mut().unwrap().start_token = Some("123".into());
        assert!(local_handle_identity(&handle).is_err());
        handle.process_identity = None;
        assert!(local_handle_identity(&handle).is_err());
        Ok(())
    }
}

#[async_trait]
impl SeatAdapter for TmuxSeatAdapter {
    fn adapter_id(&self) -> SeatAdapterId {
        SeatAdapterId::Tmux
    }

    fn adapter_version(&self) -> &str {
        TMUX_ADAPTER_VERSION
    }

    fn capability(&self) -> SeatCapability {
        SeatCapability {
            structured_questions: false,
            structured_answers: false,
            screen_observation: true,
            steer: true,
            interrupt: true,
            resume: false,
            notes: vec![
                "控制模式为 tmux_tui（现有 tmux 前台 TUI 观察与按键通道），不是 claude_sdk 或 omp_rpc 结构化 SDK/RPC 接管".into(),
                "问题由终端画面推断，保留置信与未知；原生结构化事件优先于它".into(),
                "tmux 没有原子的“核对问题并输入”，写入只证明传输，人工并发竞态仍然存在".into(),
                "画面消失不证明答案被接受".into(),
            ],
        }
    }

    async fn discover(&self) -> Result<Vec<SeatHandle>> {
        let seats = self.seat.discover_agent_seats().await?;
        let host = self.seat.host_label();
        let mut handles = Vec::with_capacity(seats.len());
        for agent in seats {
            let start_token = if self.local {
                let (pane, identity) = self.seat.local_pane_identity(&agent.pane.pane_id).await?;
                ensure!(pane.pane_pid == agent.pane.pane_pid
                    && pane.current_command == agent.pane.current_command
                    && pane.cwd == agent.pane.cwd,
                    "local tmux discovery changed during identity observation");
                Some(serde_json::to_string(&identity)?)
            } else {
                let (pane, identity) = self.seat.remote_pane_identity(&agent.pane.pane_id).await?;
                ensure!(pane.pane_pid == agent.pane.pane_pid
                    && pane.current_command == agent.pane.current_command
                    && pane.cwd == agent.pane.cwd,
                    "remote tmux discovery changed during identity observation");
                Some(serde_json::to_string(&identity)?)
            };
            handles.push(SeatHandle {
                location_id: agent.pane.pane_id.clone(),
                adapter: SeatAdapterId::Tmux,
                adapter_version: TMUX_ADAPTER_VERSION.into(),
                host: host.clone(),
                cwd: Some(agent.pane.cwd.clone()),
                remote_session_id: None,
                current_command: Some(agent.pane.current_command.clone()),
                process_identity: Some(ProcessIdentity {
                    pid: Some(agent.pane.pane_pid),
                    start_token,
                    executable: Some(agent.pane.current_command.clone()),
                }),
            });
        }
        Ok(handles)
    }

    async fn transport_live(&self, seat: &SeatHandle) -> Result<bool> {
        match self.check_handle(seat).await {
            Ok(live) => Ok(live),
            Err(error) if error.downcast_ref::<SeatRefusal>().is_some() => Ok(false),
            Err(error) => Err(error),
        }
    }

    async fn observe(&self, seat: &SeatHandle) -> Result<SeatObservation> {
        ensure!(self.check_handle(seat).await?, "tmux occupant changed");
        let capture = self.seat.capture_pane(&seat.location_id).await?;
        ensure!(self.check_handle(seat).await?, "tmux occupant changed during capture");
        ensure!(capture.pane.pane_pid == seat.process_identity.as_ref().and_then(|p| p.pid).unwrap_or(0)
            && capture.pane.current_command == seat.current_command.as_deref().unwrap_or("")
            && capture.pane.cwd == seat.cwd.as_deref().unwrap_or(""),
            "tmux capture does not match the attached occupant");
        let mut screen = TerminalScreen::new(
            capture.pane.width.max(1).min(u32::from(u16::MAX)) as u16,
            capture.pane.height.max(1).min(u32::from(u16::MAX)) as u16,
            TerminalMode::ScreenDump,
        );
        screen.feed_screen_dump(capture.raw.as_bytes());
        screen.set_capture_metadata(
            capture.cursor_x,
            capture.cursor_y,
            capture.cursor_visible,
            capture.alternate_on,
        );
        let grid = screen.grid();
        let questions = infer_questions(&grid, seat);
        let revision = self.observation_seq.fetch_add(1, Ordering::SeqCst) + 1;
        let mut unknown = Vec::new();
        if screen.unmodelled_sequences > 0 {
            unknown.push(format!(
                "画面中有 {} 段未被本解析器建模的控制序列，相关行的属性可能不完整",
                screen.unmodelled_sequences
            ));
        }
        if grid.alternate_screen {
            unknown.push("当前处于终端 alternate screen；离开该屏后内容不可恢复".into());
        }
        let mut observed_seat = seat.clone();
        observed_seat.cwd = Some(capture.pane.cwd.clone());
        observed_seat.current_command = Some(capture.pane.current_command.clone());
        observed_seat.process_identity = Some(ProcessIdentity {
            pid: Some(capture.pane.pane_pid),
            start_token: seat.process_identity.as_ref().and_then(|p| p.start_token.clone()),
            executable: Some(capture.pane.current_command.clone()),
        });
        Ok(SeatObservation {
            seat: observed_seat,
            observation_revision: revision,
            observed_at: chrono::Utc::now(),
            screen_text: grid.trimmed_text(),
            screen: Some(grid),
            questions,
            unknown,
            raw_evidence: capture.raw.into_bytes(),
        })
    }

    async fn plan_effect(
        &self,
        _seat: &SeatHandle,
        question: &SeatQuestionCandidate,
        answer: &SeatAnswer,
    ) -> Result<Option<SeatEffectPlan>> {
        let Some(input) = map_answer_to_terminal_input(question, answer)? else {
            // The mapping is not justified by what was observed: nothing may
            // be typed, and the caller records the refusal.
            return Ok(None);
        };
        Ok(Some(SeatEffectPlan::new(
            AnswerTransport::TerminalInput,
            input.clone(),
            format!("向 pane 键入 {} 字节", input.len()),
        )))
    }

    async fn preflight(
        &self,
        seat: &SeatHandle,
        question: &SeatQuestionCandidate,
        plan: &SeatEffectPlan,
    ) -> Result<SeatPreflight> {
        if let Some(expires_at) = question.expires_at_ms
            && chrono::Utc::now().timestamp_millis() >= expires_at
        {
            return Ok(SeatPreflight::Refused {
                kind: PreflightRefusalKind::QuestionGone,
                reason: "问题已超过声明的截止时间，拒绝向过期提示发送按键".into(),
            });
        }
        if !self.check_handle(seat).await.unwrap_or(false) {
            return Ok(SeatPreflight::Refused {
                kind: PreflightRefusalKind::StateChanged,
                reason: "tmux pane 进程身份、SSH 信任、前台程序或工作目录已变化，拒绝写入".into(),
            });
        }
        // Re-read the live pane. tmux has no atomic "check the question and
        // type", so the only honest guard is a fresh capture immediately
        // before the write.
        let capture = match self.seat.capture_pane(&seat.location_id).await {
            Ok(capture) => capture,
            Err(error) if error.downcast_ref::<SeatRefusal>().is_some() => {
                return Ok(SeatPreflight::Refused {
                    kind: PreflightRefusalKind::StateChanged,
                    reason: format!("pane 不可用：{error:#}"),
                });
            }
            Err(error) => return Err(error),
        };
        if capture.pane.dead {
            return Ok(SeatPreflight::Refused {
                kind: PreflightRefusalKind::StateChanged,
                reason: "pane 已 dead：进程退出，输入不会到达原 agent".into(),
            });
        }
        if let Some(expected_pid) = seat.process_identity.as_ref().and_then(|p| p.pid)
            && expected_pid > 0
            && capture.pane.pane_pid != expected_pid
        {
            return Ok(SeatPreflight::Refused {
                kind: PreflightRefusalKind::StateChanged,
                reason: format!(
                    "pane 根进程已更换：{} → {}",
                    expected_pid, capture.pane.pane_pid
                ),
            });
        }
        if let Some(expected) = seat.current_command.as_deref() {
            if !expected.is_empty() && capture.pane.current_command != expected {
                return Ok(SeatPreflight::Refused {
                    kind: PreflightRefusalKind::StateChanged,
                    reason: format!(
                        "pane 前台程序已变化：{} → {}",
                        expected, capture.pane.current_command
                    ),
                });
            }
            if !is_shell_or_wrapper(expected) {
                if is_shell_or_wrapper(&capture.pane.current_command) {
                    return Ok(SeatPreflight::Refused {
                        kind: PreflightRefusalKind::StateChanged,
                        reason: format!(
                            "pane 已退回 shell（{}），拒绝将答案发送到 shell",
                            capture.pane.current_command
                        ),
                    });
                }
                if let Ok((_, foreground_kind)) = self.seat.inspect_pane_foreground(&capture.pane).await
                    && foreground_kind.is_none()
                {
                    return Ok(SeatPreflight::Refused {
                        kind: PreflightRefusalKind::StateChanged,
                        reason: "pane 前台进程组已退回 shell，拒绝将答案发送到 shell".into(),
                    });
                }
            }
        }
        let mut screen = TerminalScreen::new(
            capture.pane.width.max(1).min(u32::from(u16::MAX)) as u16,
            capture.pane.height.max(1).min(u32::from(u16::MAX)) as u16,
            TerminalMode::ScreenDump,
        );
        screen.feed_screen_dump(capture.raw.as_bytes());
        screen.set_capture_metadata(
            capture.cursor_x,
            capture.cursor_y,
            capture.cursor_visible,
            capture.alternate_on,
        );
        let live = infer_questions(&screen.grid(), seat);
        let expected_fp = question_fingerprint(question);
        let Some(matched) = live.iter().find(|candidate| {
            candidate.question_id == question.question_id
                && question_fingerprint(candidate) == expected_fp
        }) else {
            return Ok(SeatPreflight::Refused {
                kind: PreflightRefusalKind::QuestionGone,
                reason: "现场画面上已没有相同版本的问题：可能已被人类或远端处理，或问题/选项已改写".into(),
            });
        };
        // An empty payload confirms the currently highlighted/selected option
        // with Enter; a cursor-navigation payload moves relative to that exact
        // selection before pressing Enter. If the selection moved or vanished
        // since observation, either action would confirm the wrong option.
        if (plan.payload.is_empty() || parse_nav_keys(&plan.payload).is_some())
            && (question.selected_option.is_none() || matched.selected_option != question.selected_option)
        {
            return Ok(SeatPreflight::Refused {
                kind: PreflightRefusalKind::StateChanged,
                reason: format!(
                    "现场高亮选中项已变化（{:?} → {:?}），拒绝盲按确认或方向键",
                    question.selected_option, matched.selected_option
                ),
            });
        }
        Ok(SeatPreflight::Ready {
            detail: format!(
                "pane {} 仍是 {}，同指纹问题仍在画面上",
                capture.pane.pane_id, capture.pane.current_command
            ),
        })
    }

    async fn execute_effect(
        &self,
        seat: &SeatHandle,
        plan: &SeatEffectPlan,
        fence: &SeatWriteFence,
    ) -> Result<SeatResponse> {
        let expected = seat
            .current_command
            .clone()
            .ok_or_else(|| anyhow::anyhow!("seat 没有记录前台程序，拒绝写入"))?;
        if !self.check_handle(seat).await.unwrap_or(false) {
            return Ok(SeatResponse {
                adapter: SeatAdapterId::Tmux,
                transport: AnswerTransport::TerminalInput,
                confirmation: AnswerConfirmation::NotSent {
                    reason: "写入前复核 tmux 原进程身份失败，未发送任何按键".into(),
                },
                detail: None,
            });
        }
        // The pane's process identity is the target-side incarnation fence:
        // the guarded command re-checks it on the far side, so a pane that
        // was reused by another process cannot receive this answer.
        let expected_pid = seat.process_identity.as_ref().and_then(|identity| identity.pid);
        let result = if let Some(keys) = parse_nav_keys(&plan.payload) {
            self.seat
                .send_key_sequence_verified(&seat.location_id, &keys, &expected, expected_pid)
                .await
        } else {
            self.seat
                .send_input_verified(&seat.location_id, &plan.payload, &expected, expected_pid)
                .await
        };
        terminal_write_response(result, format!(
            "按键已写入 pane（writer epoch {}）；tmux 不提供“核对问题并输入”的原子操作，也没有观察到远端确认",
            fence.lease_epoch,
        ))
    }

    async fn submit(
        &self,
        seat: &SeatHandle,
        text: &str,
        fence: &SeatWriteFence,
    ) -> Result<SeatResponse> {
        let expected = seat
            .current_command
            .clone()
            .ok_or_else(|| anyhow::anyhow!("seat 没有记录前台程序，拒绝写入"))?;
        if !self.check_handle(seat).await.unwrap_or(false) {
            return Ok(SeatResponse {
                adapter: SeatAdapterId::Tmux,
                transport: AnswerTransport::TerminalInput,
                confirmation: AnswerConfirmation::NotSent {
                    reason: "写入前复核 tmux 原进程身份失败，未发送任何文本".into(),
                },
                detail: None,
            });
        }
        let expected_pid = seat.process_identity.as_ref().and_then(|identity| identity.pid);
        let result = self
            .seat
            .send_input_verified(&seat.location_id, text, &expected, expected_pid)
            .await;
        terminal_write_response(result, format!(
            "文本已写入 pane（writer epoch {}）；未观察到远端确认",
            fence.lease_epoch,
        ))
    }

    async fn interrupt(&self, seat: &SeatHandle, fence: &SeatWriteFence) -> Result<SeatResponse> {
        let expected = seat
            .current_command
            .clone()
            .ok_or_else(|| anyhow::anyhow!("seat 没有记录前台程序，拒绝写入"))?;
        if !self.check_handle(seat).await.unwrap_or(false) {
            return Ok(SeatResponse {
                adapter: SeatAdapterId::Tmux,
                transport: AnswerTransport::TerminalInput,
                confirmation: AnswerConfirmation::NotSent {
                    reason: "中断前复核 tmux 原进程身份失败，未发送中断按键".into(),
                },
                detail: None,
            });
        }
        let expected_pid = seat.process_identity.as_ref().and_then(|identity| identity.pid);
        let result = self
            .seat
            .send_keys_verified(&seat.location_id, "C-c", &expected, expected_pid)
            .await;
        terminal_write_response(result, format!(
            "已发送中断按键（writer epoch {}）；未观察到远端确认",
            fence.lease_epoch,
        ))
    }
}

/// A guarded target-side refusal proves that no input was attempted.
/// SshExecutor keeps every post-spawn uncertainty/non-success in ExecResult;
/// send_*_verified wraps that complete result in ExecFailure. Preserve it as
/// Unknown, including stdout/stderr and local-reap observations. Other errors
/// on this exact call path are command validation/spawn failures before send.
fn terminal_write_response(result: Result<ExecResult>, sent_detail: String) -> Result<SeatResponse> {
    let (confirmation, detail) = match result {
        Ok(_) => (AnswerConfirmation::Unconfirmed, Some(sent_detail)),
        Err(error) => {
            if let Some(refusal) = error.downcast_ref::<SeatRefusal>() {
                (AnswerConfirmation::NotSent {
                    reason: format!("受管通道拒绝了这次写入：{refusal}"),
                }, None)
            } else if let Some(failure) = error.downcast_ref::<ExecFailure>() {
                (AnswerConfirmation::Unknown {
                    reason: format!("写入结果未知；保留原执行证据，不自动重发：{error:#}"),
                }, Some(serde_json::to_string(&failure.result)?))
            } else {
                (AnswerConfirmation::NotSent {
                    reason: format!("写入派发前失败：{error:#}"),
                }, None)
            }
        }
    };
    Ok(SeatResponse {
        adapter: SeatAdapterId::Tmux,
        transport: AnswerTransport::TerminalInput,
        confirmation,
        detail,
    })
}

const MAX_CURSOR_NAV_STEPS: usize = 16;

/// Decode a pure cursor-navigation payload (`\x1b[A` / `\x1b[B` repeated) into
/// tmux key names ending with `Enter`. Returns `None` for empty or literal text.
fn parse_nav_keys(payload: &str) -> Option<Vec<&'static str>> {
    if payload.is_empty() {
        return None;
    }
    let mut rest = payload;
    let mut keys = Vec::new();
    while !rest.is_empty() {
        if let Some(after) = rest.strip_prefix("\x1b[A") {
            keys.push("Up");
            rest = after;
        } else {
            let after = rest.strip_prefix("\x1b[B")?;
            keys.push("Down");
            rest = after;
        }
        if keys.len() > MAX_CURSOR_NAV_STEPS {
            return None;
        }
    }
    if keys.is_empty() {
        return None;
    }
    keys.push("Enter");
    Some(keys)
}

/// Match an allow/deny decision to an unambiguous single-shot option in a menu
/// dialog (never escalating to session-wide or permanent rules).
fn match_permission_option(options: &[SeatOption], allow: bool) -> Option<&SeatOption> {
    let matches: Vec<&SeatOption> = options
        .iter()
        .filter(|option| {
            let normalized = option.label.trim().to_ascii_lowercase();
            if allow {
                matches!(normalized.as_str(), "approve" | "yes" | "allow")
            } else {
                matches!(normalized.as_str(), "deny" | "no" | "reject" | "cancel")
            }
        })
        .collect();
    if matches.len() == 1 {
        Some(matches[0])
    } else {
        None
    }
}

/// Map a decision onto the narrowest terminal input that is justified by
/// what was observed. `Ok(None)` means the mapping is not justified and the
/// adapter must not type anything.
pub fn map_answer_to_terminal_input(
    question: &SeatQuestionCandidate,
    answer: &SeatAnswer,
) -> Result<Option<String>> {
    if question.source_kind != QuestionSourceKind::TerminalInference {
        // A structured question must be answered through its own protocol.
        return Ok(None);
    }
    let resolved_option_id: Option<String> = if let Some(allow) = answer.allow {
        if is_yes_no_prompt(&question.text) {
            return Ok(Some(if allow { "y".into() } else { "n".into() }));
        }
        let Some(matched) = match_permission_option(&question.options, allow) else {
            return Ok(None);
        };
        Some(matched.option_id.clone())
    } else {
        if let Some(text) = &answer.text {
            if !text.is_empty() {
                return Ok(Some(text.clone()));
            }
        }
        answer.option_id.clone()
    };
    let Some(option_id) = resolved_option_id else {
        return Ok(None);
    };
    let Some((target_idx, option)) = question
        .options
        .iter()
        .enumerate()
        .find(|(_, option)| option.option_id == option_id)
    else {
        return Ok(None);
    };
    if let Some(native) = &option.native_value {
        return Ok(Some(native.clone()));
    }
    // The remote agent's own selection is marked on screen: pressing Enter
    // accepts what the remote agent already selected, and a verified relative
    // offset navigates from that observed cursor position to the target option.
    if let Some(current_id) = question.selected_option.as_deref() {
        if current_id == option_id {
            return Ok(Some(String::new()));
        }
        if let Some(current_idx) = question
            .options
            .iter()
            .position(|candidate| candidate.option_id == current_id)
        {
            let delta = target_idx as isize - current_idx as isize;
            let steps = delta.unsigned_abs();
            if steps > 0 && steps <= MAX_CURSOR_NAV_STEPS {
                let step = if delta > 0 { "\x1b[B" } else { "\x1b[A" };
                return Ok(Some(step.repeat(steps)));
            }
        }
    }
    Ok(None)
}

/// True when the observed prompt really was a yes/no prompt.
pub fn is_yes_no_prompt(text: &str) -> bool {
    const MARKERS: &[&str] = &["(y/N)", "(Y/n)", "(y/n)", "[Y/n]", "[y/N]", "[y/n]", "(y/N/n)"];
    MARKERS.iter().any(|marker| text.contains(marker))
}

/// True when the line reads like something the remote agent is asking.
fn looks_like_question(text: &str) -> bool {
    if text.ends_with('?') || text.ends_with('？') || is_yes_no_prompt(text) {
        return true;
    }
    const MARKERS: &[&str] = &[
        "Do you want",
        "Would you like",
        "Proceed",
        "Press Enter",
        "Allow ",
        "Permission",
    ];
    MARKERS.iter().any(|marker| text.contains(marker))
}

struct ParsedOptionMarker {
    /// Byte length consumed from the start of the trimmed line.
    marker_bytes: usize,
    /// True when the line began with a TUI cursor glyph (`❯`, `›`, `➤`, …).
    cursor_marked: bool,
    /// Numeric key when the option carries a numbered prefix (`1. `, `2) `),
    /// including after a cursor glyph (`❯ 1. Yes`).
    numeric: Option<String>,
}

fn parse_numeric_prefix(text: &str) -> Option<(usize, String)> {
    let bytes = text.as_bytes();
    let digits = bytes.iter().take_while(|byte| byte.is_ascii_digit()).count();
    if digits > 0
        && digits <= 2
        && let Some(&marker) = bytes.get(digits)
        && (marker == b'.' || marker == b')')
        && bytes.get(digits + 1) == Some(&b' ')
    {
        let value = text[..digits].to_string();
        return Some((digits + 2, value));
    }
    None
}

fn parse_secondary_marker(text: &str) -> Option<usize> {
    for bullet in ["◉", "○", "●", "◦", "•"] {
        if let Some(rest) = text.strip_prefix(bullet)
            && rest.starts_with(' ')
        {
            return Some(bullet.len() + 1);
        }
    }
    if text.starts_with('[')
        && let Some(close) = text.find(']')
        && close == 2
        && text.as_bytes().get(3) == Some(&b' ')
    {
        return Some(4);
    }
    None
}

/// Parse an option marker at the start of `text`, when the line really is an
/// option line. Handles combined cursor + numbered/radio markers (`❯ 1. Yes`,
/// `❯ ◉ Canary`) and Nerd Font chevrons (`\u{f054} Approve`) so moving the
/// cursor preserves the option's label and numeric key.
fn parse_option_marker(text: &str) -> Option<ParsedOptionMarker> {
    if let Some((len, num)) = parse_numeric_prefix(text) {
        return Some(ParsedOptionMarker {
            marker_bytes: len,
            cursor_marked: false,
            numeric: Some(num),
        });
    }
    for marker in [
        "❯", "›", "➤", "➜", "»", "▸", "▶", "→", "\u{f054}", "•", "◦", "●", "○", "◉", "*", "-", ">",
    ] {
        if let Some(rest) = text.strip_prefix(marker)
            && rest.starts_with(' ')
        {
            let cursor_marked = CURSOR_MARKERS.contains(&marker);
            let after_space = &rest[1..];
            let extra_ws = after_space.len() - after_space.trim_start().len();
            let candidate = &after_space[extra_ws..];
            if let Some((num_len, num)) = parse_numeric_prefix(candidate) {
                return Some(ParsedOptionMarker {
                    marker_bytes: marker.len() + 1 + extra_ws + num_len,
                    cursor_marked,
                    numeric: Some(num),
                });
            }
            if cursor_marked
                && let Some(sec_len) = parse_secondary_marker(candidate)
            {
                return Some(ParsedOptionMarker {
                    marker_bytes: marker.len() + 1 + extra_ws + sec_len,
                    cursor_marked: true,
                    numeric: None,
                });
            }
            return Some(ParsedOptionMarker {
                marker_bytes: marker.len() + 1,
                cursor_marked,
                numeric: None,
            });
        }
    }
    if let Some(len) = parse_secondary_marker(text) {
        return Some(ParsedOptionMarker {
            marker_bytes: len,
            cursor_marked: false,
            numeric: None,
        });
    }
    None
}

fn is_box_horizontal_char(ch: char) -> bool {
    matches!(ch, '─' | '═' | '━' | ' ')
}

/// Extract the title from a Unicode box top border (`╭─ Title ───╮` or `┌─ Title ───┐`).
/// Stripping the frame keeps the semantic question text invariant across terminal resize.
fn parse_box_top_title(trimmed: &str) -> Option<String> {
    let inner = trimmed
        .strip_prefix('╭')
        .and_then(|s| s.strip_suffix('╮'))
        .or_else(|| trimmed.strip_prefix('┌').and_then(|s| s.strip_suffix('┐')))?;
    let title = inner
        .trim_matches(is_box_horizontal_char)
        .trim();
    if title.is_empty() {
        None
    } else {
        Some(title.to_string())
    }
}

fn is_box_divider(trimmed: &str) -> bool {
    trimmed
        .strip_prefix('├')
        .and_then(|s| s.strip_suffix('┤'))
        .is_some_and(|inner| !inner.is_empty() && inner.chars().all(is_box_horizontal_char))
}

fn is_box_bottom(trimmed: &str) -> bool {
    trimmed
        .strip_prefix('╰')
        .and_then(|s| s.strip_suffix('╯'))
        .or_else(|| trimmed.strip_prefix('└').and_then(|s| s.strip_suffix('┘')))
        .is_some_and(|inner| !inner.is_empty() && inner.chars().all(is_box_horizontal_char))
}

/// Strip outer vertical box borders (`│ ... │`), returning the byte offset of
/// the inner content inside `raw` along with the inner slice.
fn strip_box_sides(raw: &str) -> Option<(usize, &str)> {
    let trimmed_start = raw.trim_start();
    let left_offset = raw.len() - trimmed_start.len();
    if !trimmed_start.starts_with('│') {
        return None;
    }
    let trimmed_end = raw.trim_end();
    if !trimmed_end.ends_with('│') {
        return None;
    }
    let bar_len = '│'.len_utf8();
    let inner_start = left_offset + bar_len;
    let inner_end = trimmed_end.len().checked_sub(bar_len)?;
    if inner_start > inner_end {
        return None;
    }
    Some((inner_start, &raw[inner_start..inner_end]))
}

fn is_dialog_footer(trimmed: &str) -> bool {
    trimmed.contains("↑/↓")
        || (trimmed.contains("navigate") && trimmed.contains("cancel"))
        || (trimmed.contains("choose") && trimmed.contains("select"))
        || (trimmed.contains("select") && trimmed.contains("cancel"))
}

fn looks_like_permission_options(options: &[SeatOption]) -> bool {
    let has_allow = options
        .iter()
        .any(|o| matches!(o.label.trim().to_ascii_lowercase().as_str(), "approve" | "yes" | "allow"));
    let has_deny = options
        .iter()
        .any(|o| matches!(o.label.trim().to_ascii_lowercase().as_str(), "deny" | "no" | "reject"));
    has_allow && has_deny
}

fn disambiguate_duplicate_options(options: &mut [SeatOption]) {
    let mut label_counts: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
    for option in options.iter() {
        *label_counts.entry(option.label.clone()).or_insert(0) += 1;
    }
    let mut seen_counts: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
    for (idx, option) in options.iter_mut().enumerate() {
        let total = label_counts.get(&option.label).copied().unwrap_or(1);
        if total > 1 {
            let occ = seen_counts.entry(option.label.clone()).or_insert(0);
            *occ += 1;
            if option.meaning.is_none() {
                option.meaning = Some(format!("同名选项 #{occ}/{total}（第 {} 项）", idx + 1));
            }
        }
    }
}

fn build_question_candidate(
    seat: &SeatHandle,
    text: String,
    title: Option<String>,
    mut options: Vec<SeatOption>,
    mut highlighted_ids: Vec<String>,
    mut cursor_marked_ids: Vec<String>,
    revision: u64,
) -> SeatQuestionCandidate {
    disambiguate_duplicate_options(&mut options);
    let question_kind = if is_yes_no_prompt(&text)
        || text.starts_with("Allow tool:")
        || text.contains("Permission")
        || looks_like_permission_options(&options)
    {
        QuestionKind::ToolPermission
    } else if title
        .as_deref()
        .is_some_and(|t| t.eq_ignore_ascii_case("ask") || t.starts_with("Ask "))
    {
        QuestionKind::Information
    } else {
        QuestionKind::Planning
    };
    let mut unknown = vec!["问题类型由终端形状推断，原程序没有声明其语义".to_string()];
    let (selected, confidence) = if highlighted_ids.len() == 1 {
        unknown.push("选中项依据画面保留的高亮属性判断；高亮本身不代表答案已被接受".to_string());
        (
            Some(highlighted_ids.remove(0)),
            Confidence::medium("终端画面显示提问、选项，并保留了一处高亮属性"),
        )
    } else if highlighted_ids.len() > 1 {
        unknown.push("选中项未知：多处选项同时带高亮属性，无法唯一判定当前选中项".to_string());
        (
            None,
            Confidence::medium("终端画面显示提问与选项，但存在多处高亮，选中状态不唯一"),
        )
    } else if cursor_marked_ids.len() == 1 {
        unknown.push("选中项依据选项行前的光标标记推断，屏幕未保留高亮属性".to_string());
        (
            Some(cursor_marked_ids.remove(0)),
            Confidence::medium("终端画面显示提问、选项，并观察到一处光标标记"),
        )
    } else if cursor_marked_ids.len() > 1 {
        unknown.push("选中项未知：多处选项行前出现光标标记，无法唯一判定当前选中项".to_string());
        (
            None,
            Confidence::medium("终端画面显示提问与选项，但存在多处光标标记"),
        )
    } else {
        unknown.push("选中项未知：画面没有保留可判定的高亮属性，也没有光标标记".to_string());
        (
            None,
            Confidence::medium("终端画面显示提问与选项，但没有可判定的选中状态"),
        )
    };
    let confidence = if options.is_empty() {
        unknown.push("画面上只看到提问，没有可识别的选项".to_string());
        Confidence::low("终端画面只有一行提问文字")
    } else {
        confidence
    };
    let question_id = inferred_question_id(seat, &text, &options);
    SeatQuestionCandidate {
        question_id,
        source_kind: QuestionSourceKind::TerminalInference,
        question_kind,
        native_request_id: None,
        native_tool_use_id: None,
        native_payload: None,
        title,
        text,
        options,
        selected_option: selected,
        confidence,
        unknown,
        observed_screen_revision: revision,
        expires_at_ms: None,
    }
}

struct BoxBodyRow<'a> {
    row: usize,
    raw: &'a str,
    inner_offset: usize,
    inner: &'a str,
    blank_before: bool,
}

fn parse_boxed_question(
    grid: &ScreenGrid,
    start_row: usize,
    title: String,
    seat: &SeatHandle,
) -> Option<(usize, SeatQuestionCandidate)> {
    let mut end_row = start_row;
    let mut in_footer = false;
    let mut has_footer = false;
    let mut saw_blank = false;
    let mut body: Vec<BoxBodyRow<'_>> = Vec::new();
    for r in (start_row + 1)..grid.lines.len() {
        let raw = &grid.lines[r].text;
        let trimmed = raw.trim();
        if is_box_bottom(trimmed) {
            end_row = r;
            break;
        }
        if is_box_divider(trimmed) {
            end_row = r;
            in_footer = true;
            continue;
        }
        let Some((inner_offset, inner)) = strip_box_sides(raw) else {
            break;
        };
        end_row = r;
        let inner_trimmed = inner.trim();
        if inner_trimmed.is_empty() {
            saw_blank = true;
            continue;
        }
        if is_dialog_footer(inner_trimmed) {
            has_footer = true;
            in_footer = true;
            continue;
        }
        if !in_footer {
            body.push(BoxBodyRow {
                row: r,
                raw,
                inner_offset,
                inner,
                blank_before: saw_blank,
            });
            saw_blank = false;
        }
    }
    if body.is_empty() {
        return None;
    }

    // Determine whether any row carries an explicit option marker or highlight,
    // and infer the option label indentation column from cursor-marked rows so
    // unselected plain-text sibling options inside OMP dialogs are captured.
    let mut has_marked_or_highlighted = false;
    let mut option_label_col: Option<usize> = None;
    for entry in &body {
        let inner_trimmed = entry.inner.trim();
        let leading_bytes = entry.inner.len() - entry.inner.trim_start().len();
        let parsed = parse_option_marker(inner_trimmed);
        let text_start_char = entry.raw[..entry.inner_offset + leading_bytes].chars().count();
        let text_end_char = text_start_char + inner_trimmed.chars().count();
        let highlighted = grid
            .highlighted_range(entry.row)
            .is_some_and(|(s, e)| text_start_char < e && s < text_end_char);
        if parsed.is_some() || highlighted {
            has_marked_or_highlighted = true;
        }
        if let Some(ref marker) = parsed
            && marker.cursor_marked
        {
            let after = &inner_trimmed[marker.marker_bytes..];
            let extra_ws = after.len() - after.trim_start().len();
            let col = entry.inner[..leading_bytes].chars().count()
                + inner_trimmed[..marker.marker_bytes + extra_ws].chars().count();
            option_label_col.get_or_insert(col);
        }
    }

    let title_is_dialog = looks_like_question(&title)
        || title.eq_ignore_ascii_case("ask")
        || title.starts_with("Ask ")
        || title.starts_with("Confirm");
    if !(title_is_dialog || (has_footer && has_marked_or_highlighted)) {
        return None;
    }

    let mut context_lines: Vec<String> = Vec::new();
    let mut options: Vec<SeatOption> = Vec::new();
    let mut highlighted_ids: Vec<String> = Vec::new();
    let mut cursor_marked_ids: Vec<String> = Vec::new();
    for entry in &body {
        let inner_trimmed = entry.inner.trim();
        let leading_bytes = entry.inner.len() - entry.inner.trim_start().len();
        let leading_chars = entry.inner[..leading_bytes].chars().count();
        let parsed = parse_option_marker(inner_trimmed);
        let text_start_char = entry.raw[..entry.inner_offset + leading_bytes].chars().count();
        let text_end_char = text_start_char + inner_trimmed.chars().count();
        let highlight = grid.highlighted_range(entry.row);
        let highlighted = highlight.is_some_and(|(s, e)| text_start_char < e && s < text_end_char);

        // Once options have started, a blank line followed by an unmarked plain
        // line (such as a `Submit` button below radio choices) ends the option block.
        if !options.is_empty() && entry.blank_before && parsed.is_none() && !highlighted {
            break;
        }

        let aligned_sibling = option_label_col
            .is_some_and(|col| col >= 2 && leading_chars == col);
        let is_option = parsed.is_some() || highlighted || aligned_sibling;
        if !is_option {
            if options.is_empty() {
                context_lines.push(inner_trimmed.to_string());
                continue;
            } else {
                break;
            }
        }

        let (label, label_start, native_value, cursor_marked) = match parsed {
            Some(marker) => {
                let after = &inner_trimmed[marker.marker_bytes..];
                let extra_ws = after.len() - after.trim_start().len();
                let label = after[extra_ws..].trim_end().to_string();
                let start_char = entry.raw
                    [..entry.inner_offset + leading_bytes + marker.marker_bytes + extra_ws]
                    .chars()
                    .count();
                (label, start_char, marker.numeric, marker.cursor_marked)
            }
            None => (inner_trimmed.to_string(), text_start_char, None, false),
        };
        if label.is_empty() {
            break;
        }
        let option_id = format!("opt-{}", options.len() + 1);
        if cursor_marked {
            cursor_marked_ids.push(option_id.clone());
        }
        if let Some((start_char, end_char)) = highlight {
            let label_end = label_start + label.chars().count();
            if label_start < end_char && start_char < label_end {
                highlighted_ids.push(option_id.clone());
            }
        }
        options.push(SeatOption {
            option_id,
            label,
            meaning: None,
            native_value,
        });
        if options.len() >= 8 {
            break;
        }
    }

    if options.is_empty() && !looks_like_question(&title) {
        return None;
    }

    let text = if context_lines.is_empty() {
        title.clone()
    } else {
        format!("{title}\n{}", context_lines.join("\n"))
    };
    Some((
        end_row,
        build_question_candidate(
            seat,
            text,
            Some(title),
            options,
            highlighted_ids,
            cursor_marked_ids,
            grid.revision,
        ),
    ))
}

/// Infer the open questions from a reconstructed screen.
///
/// The inference is deliberately narrow: it reports a question only when the
/// screen shows one, it names the options it actually saw, and it states
/// what it could not determine. It never invents a selection.
pub fn infer_questions(grid: &ScreenGrid, seat: &SeatHandle) -> Vec<SeatQuestionCandidate> {
    let mut questions = Vec::new();
    let rows: Vec<usize> = (0..grid.lines.len())
        .filter(|row| !grid.lines[*row].text.trim().is_empty())
        .collect();
    if rows.is_empty() {
        return questions;
    }
    let start = rows.len().saturating_sub(24);
    let mut consumed_until: Option<usize> = None;
    for (offset, &row) in rows[start..].iter().enumerate() {
        if consumed_until.is_some_and(|end| row <= end) {
            continue;
        }
        let text = grid.lines[row].text.trim().to_string();
        if let Some(title) = parse_box_top_title(&text) {
            if let Some((end_row, candidate)) = parse_boxed_question(grid, row, title, seat) {
                consumed_until = Some(end_row);
                questions.push(candidate);
            }
            continue;
        }
        if !looks_like_question(&text) {
            continue;
        }
        let mut options: Vec<SeatOption> = Vec::new();
        let mut highlighted_ids: Vec<String> = Vec::new();
        let mut cursor_marked_ids: Vec<String> = Vec::new();
        for &next in rows[start + offset + 1..].iter() {
            let raw = &grid.lines[next].text;
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            let parsed_marker = parse_option_marker(trimmed);
            let highlight = grid.highlighted_range(next);
            if parsed_marker.is_none() && highlight.is_none() {
                break;
            }
            let leading = raw.len() - raw.trim_start().len();
            let (label, label_start, native_value, cursor_marked) = match parsed_marker {
                Some(parsed) => {
                    let after_marker = &trimmed[parsed.marker_bytes..];
                    let extra_ws = after_marker.len() - after_marker.trim_start().len();
                    let label = after_marker[extra_ws..].trim_end().to_string();
                    let start_char = raw[..leading + parsed.marker_bytes + extra_ws].chars().count();
                    (label, start_char, parsed.numeric, parsed.cursor_marked)
                }
                None => {
                    let start_char = raw[..leading].chars().count();
                    (trimmed.to_string(), start_char, None, false)
                }
            };
            if label.is_empty() {
                break;
            }
            let option_id = format!("opt-{}", options.len() + 1);
            if cursor_marked {
                cursor_marked_ids.push(option_id.clone());
            }
            options.push(SeatOption {
                option_id: option_id.clone(),
                label: label.clone(),
                meaning: None,
                native_value,
            });
            if let Some((start_char, end_char)) = highlight {
                let label_end = label_start + label.chars().count();
                if label_start < end_char && start_char < label_end {
                    highlighted_ids.push(option_id.clone());
                }
            }
            if options.len() >= 8 {
                break;
            }
        }
        // An unboxed bare `?` line with zero options and no `(y/N)` marker that
        // is followed by later screen lines (such as welcome tips or scrolled
        // prose above an active composer) is historical text, not an open prompt.
        if options.is_empty() && !is_yes_no_prompt(&text) && start + offset + 1 < rows.len() {
            continue;
        }
        questions.push(build_question_candidate(
            seat,
            text,
            None,
            options,
            highlighted_ids,
            cursor_marked_ids,
            grid.revision,
        ));
    }
    questions
}

/// Ensure a tmux adapter's answer was produced for a terminal question.
pub fn ensure_terminal_question(question: &SeatQuestionCandidate) -> Result<()> {
    ensure!(
        question.source_kind == QuestionSourceKind::TerminalInference,
        "structured questions must be answered through their own protocol"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::seat::ConfidenceLevel;
    use crate::terminal::{CellStyle, TerminalColor};

    #[test]
    fn uncertain_execution_retains_complete_evidence_and_is_never_not_sent() -> Result<()> {
        use anyhow::Context;
        use crate::executor::{ExecDiagnostic, ExecOutcome, ExecUncertainty};
        let original = ExecResult {
            stdout: "original output\n\0字节".into(),
            stderr: "original SSH diagnostic\n".into(),
            exit_code: 255,
            timed_out: false,
            execution_id: Some(uuid::Uuid::new_v4()),
            outcome: Some(ExecOutcome::Unknown),
            diagnostic: Some(ExecDiagnostic {
                reason: ExecUncertainty::SshExit255,
                local_process_reaped: true,
                reconciliation: "local reap does not prove remote stop".into(),
            }),
        };
        let expected = serde_json::to_value(&original)?;
        let response = terminal_write_response(
            Err(ExecFailure { result: original }.into()), "must not claim written".into(),
        )?;
        assert!(matches!(response.confirmation, AnswerConfirmation::Unknown { .. }));
        let retained: serde_json::Value = serde_json::from_str(
            response.detail.as_deref().context("original ExecFailure must be retained")?,
        )?;
        assert_eq!(retained, expected);
        // The explicit target-side precondition refusal remains a no-send
        // observation, distinct from the post-spawn uncertainty above.
        let refused = terminal_write_response(
            Err(SeatRefusal::PaneReplaced.into()), "must not claim written".into(),
        )?;
        assert!(matches!(refused.confirmation, AnswerConfirmation::NotSent { .. }));
        assert!(refused.detail.is_none());
        Ok(())
    }

    fn handle() -> SeatHandle {
        SeatHandle {
            location_id: "%3".into(),
            adapter: SeatAdapterId::Tmux,
            adapter_version: TMUX_ADAPTER_VERSION.into(),
            host: "local".into(),
            cwd: Some("/project".into()),
            remote_session_id: None,
            current_command: Some("claude".into()),
            process_identity: None,
        }
    }

    fn screen(lines: &[(&str, bool)]) -> ScreenGrid {
        let mut terminal = TerminalScreen::new(40, lines.len() as u16, TerminalMode::ScreenDump);
        let mut bytes = Vec::new();
        for (line, highlight) in lines {
            if *highlight {
                bytes.extend_from_slice(b"\x1b[7m");
            }
            bytes.extend_from_slice(line.as_bytes());
            if *highlight {
                bytes.extend_from_slice(b"\x1b[0m");
            }
            bytes.push(b'\n');
        }
        terminal.feed_screen_dump(&bytes);
        terminal.grid()
    }

    #[test]
    fn a_question_with_highlighted_option_is_reported() {
        let grid = screen(&[
            ("Do you want to continue?", false),
            ("  yes", true),
            ("  no", false),
        ]);
        let questions = infer_questions(&grid, &handle());
        assert_eq!(questions.len(), 1);
        let question = &questions[0];
        assert_eq!(question.source_kind, QuestionSourceKind::TerminalInference);
        assert_eq!(question.options.len(), 1);
        assert_eq!(question.selected_option.as_deref(), Some("opt-1"));
        assert_eq!(question.confidence.level, ConfidenceLevel::Medium);
    }

    #[test]
    fn selection_requires_a_visible_marker_not_option_position() {
        for (first, expected) in [("  ❯ yes", Some("opt-1")), ("  - yes", None)] {
            let grid = screen(&[("Do you want to continue?", false), (first, false), ("  - no", false)]);
            let question = &infer_questions(&grid, &handle())[0];
            assert_eq!(question.options.len(), 2);
            assert_eq!(question.selected_option.as_deref(), expected);
        }
    }

    #[test]
    fn numbered_options_map_to_their_number() {
        let grid = screen(&[("Pick one?", false), ("  1. alpha", false), ("  2) beta", false)]);
        let question = &infer_questions(&grid, &handle())[0];
        assert_eq!(question.options[0].native_value.as_deref(), Some("1"));
        assert_eq!(question.options[1].native_value.as_deref(), Some("2"));
        let answer = SeatAnswer {
            option_id: Some("opt-2".into()),
            text: None,
            allow: None,
            reason: "fixture".into(),
        };
        let mapped = map_answer_to_terminal_input(question, &answer).unwrap();
        assert_eq!(mapped.as_deref(), Some("2"));
    }

    #[test]
    fn a_yes_no_prompt_accepts_only_allow_or_deny() {
        let grid = screen(&[("Continue? (y/N)", false)]);
        let question = &infer_questions(&grid, &handle())[0];
        let allow = SeatAnswer {
            option_id: None,
            text: None,
            allow: Some(true),
            reason: "fixture".into(),
        };
        assert_eq!(
            map_answer_to_terminal_input(question, &allow)
                .unwrap()
                .as_deref(),
            Some("y")
        );
        let deny = SeatAnswer {
            option_id: None,
            text: None,
            allow: Some(false),
            reason: "fixture".into(),
        };
        assert_eq!(
            map_answer_to_terminal_input(question, &deny)
                .unwrap()
                .as_deref(),
            Some("n")
        );
    }

    #[test]
    fn an_unmapped_decision_sends_nothing() {
        let grid = screen(&[("Pick one?", false), ("  - alpha", false), ("  - beta", false)]);
        let question = &infer_questions(&grid, &handle())[0];
        assert_eq!(question.options[0].label, "alpha");
        assert_eq!(question.options[0].native_value, None);
        assert_eq!(question.selected_option, None);
        let answer = SeatAnswer {
            option_id: Some("opt-1".into()),
            text: None,
            allow: None,
            reason: "fixture".into(),
        };
        assert_eq!(map_answer_to_terminal_input(question, &answer).unwrap(), None);
    }

    #[test]
    fn reverse_video_is_the_only_selection_marker() {
        let style = CellStyle {
            reverse: true,
            ..CellStyle::default()
        };
        assert!(style.marks_selection());
        let bold = CellStyle {
            bold: true,
            ..CellStyle::default()
        };
        assert!(!bold.marks_selection());
        let coloured = CellStyle {
            foreground: TerminalColor::Indexed(3),
            ..CellStyle::default()
        };
        assert!(!coloured.marks_selection());
    }

    #[test]
    fn boxed_omp_select_preserves_ansi_highlight_duplicates_cjk_and_resize_invariance() {
        let wide_dump = concat!(
            "\x1b[38;5;236m╭─\x1b[1m\x1b[38;5;39m 请选择要执行的修复方案？ \x1b[0m\x1b[38;5;236m───────────────────────────────────────────────────────────────────────╮\n",
            "│\x1b[39m                                                                                                  \x1b[38;5;236m│\n",
            "│\x1b[39m \x1b[48;5;235m \x1b[38;5;39m\u{f054} 继续\x1b[39m                                                                                         \x1b[49m \x1b[38;5;236m│\n",
            "│\x1b[39m    继续                                                                                          \x1b[38;5;236m│\n",
            "│\x1b[39m    中止并保留现场                                                                                \x1b[38;5;236m│\n",
            "│\x1b[39m \x1b[38;5;246m↑/↓ navigate  \u{f0311} select  \u{f12b7} cancel\x1b[39m                                                                 \x1b[38;5;236m│\n",
            "╰──────────────────────────────────────────────────────────────────────────────────────────────────╯\n",
        );
        let mut t_wide = TerminalScreen::new(100, 10, TerminalMode::ScreenDump);
        t_wide.feed_screen_dump(wide_dump.as_bytes());
        let q_wide = infer_questions(&t_wide.grid(), &handle());
        assert_eq!(q_wide.len(), 1);
        assert_eq!(q_wide[0].text, "请选择要执行的修复方案？");
        assert_eq!(q_wide[0].options.len(), 3);
        assert_eq!(q_wide[0].options[0].label, "继续");
        assert_eq!(q_wide[0].options[1].label, "继续");
        assert_eq!(q_wide[0].options[2].label, "中止并保留现场");
        assert!(q_wide[0].options[0].meaning.as_deref().is_some_and(|m| m.contains("#1/2")));
        assert!(q_wide[0].options[1].meaning.as_deref().is_some_and(|m| m.contains("#2/2")));
        assert_eq!(q_wide[0].selected_option.as_deref(), Some("opt-1"));

        // After moving cursor down to opt-2 and resizing pane to 60 cols:
        let narrow_dump = concat!(
            "\x1b[38;5;236m╭─\x1b[1m\x1b[38;5;39m 请选择要执行的修复方案？ \x1b[0m\x1b[38;5;236m───────────────────────────────╮\n",
            "│\x1b[39m                                                          \x1b[38;5;236m│\n",
            "│\x1b[39m    继续                                                  \x1b[38;5;236m│\n",
            "│\x1b[39m \x1b[48;5;235m \x1b[38;5;39m\u{f054} 继续\x1b[39m                                                 \x1b[49m \x1b[38;5;236m│\n",
            "│\x1b[39m    中止并保留现场                                        \x1b[38;5;236m│\n",
            "│\x1b[39m \x1b[38;5;246m↑/↓ navigate  \u{f0311} select  \u{f12b7} cancel\x1b[39m                         \x1b[38;5;236m│\n",
            "╰──────────────────────────────────────────────────────────╯\n",
        );
        let mut t_narrow = TerminalScreen::new(60, 10, TerminalMode::ScreenDump);
        t_narrow.feed_screen_dump(narrow_dump.as_bytes());
        let q_narrow = infer_questions(&t_narrow.grid(), &handle());
        assert_eq!(q_narrow.len(), 1);
        assert_eq!(q_narrow[0].question_id, q_wide[0].question_id);
        assert_eq!(question_fingerprint(&q_narrow[0]), question_fingerprint(&q_wide[0]));
        assert_eq!(q_narrow[0].selected_option.as_deref(), Some("opt-2"));

        // Relative navigation from opt-2 to opt-3 produces one Down + Enter.
        let nav = map_answer_to_terminal_input(
            &q_narrow[0],
            &SeatAnswer {
                option_id: Some("opt-3".into()),
                text: None,
                allow: None,
                reason: "select third option".into(),
            },
        )
        .unwrap();
        assert_eq!(nav.as_deref(), Some("\x1b[B"));
        assert_eq!(parse_nav_keys(nav.as_deref().unwrap()), Some(vec!["Down", "Enter"]));
    }

    #[test]
    fn boxed_omp_tool_approval_and_ask_dialogs_parse_and_map_safely() {
        let approval_dump = concat!(
            "\x1b[38;5;236m╭─\x1b[1m\x1b[38;5;39m Allow tool: bash \x1b[0m\x1b[38;5;236m───────────────────────────────────────────────────────────────────────────────╮\n",
            "│\x1b[39m \x1b[38;5;39mCommand: echo HELLO_V104\x1b[39m                                                                         \x1b[38;5;236m│\n",
            "│\x1b[39m \x1b[1m\x1b[38;5;39m\u{f054} Approve\x1b[0m                                                                                        \x1b[38;5;236m│\n",
            "│\x1b[39m   Approve bash for this session                                                                  \x1b[38;5;236m│\n",
            "│\x1b[39m   Deny                                                                                           \x1b[38;5;236m│\n",
            "├──────────────────────────────────────────────────────────────────────────────────────────────────┤\n",
            "│\x1b[39m \x1b[38;5;246m↑/↓ choose · \u{f0311} select · \u{f12b7} deny\x1b[39m                                                                \x1b[38;5;236m│\n",
            "╰──────────────────────────────────────────────────────────────────────────────────────────────────╯\n",
        );
        let mut t_app = TerminalScreen::new(100, 10, TerminalMode::ScreenDump);
        t_app.feed_screen_dump(approval_dump.as_bytes());
        let qa = infer_questions(&t_app.grid(), &handle());
        assert_eq!(qa.len(), 1);
        assert_eq!(qa[0].question_kind, QuestionKind::ToolPermission);
        assert_eq!(qa[0].text, "Allow tool: bash\nCommand: echo HELLO_V104");
        assert_eq!(qa[0].options.len(), 3);
        assert_eq!(qa[0].selected_option.as_deref(), Some("opt-1"));
        // Single-shot allow confirms opt-1 (Enter); deny navigates Down×2 to opt-3.
        assert_eq!(
            map_answer_to_terminal_input(&qa[0], &SeatAnswer { option_id: None, text: None, allow: Some(true), reason: "allow".into() }).unwrap().as_deref(),
            Some("")
        );
        let deny = map_answer_to_terminal_input(&qa[0], &SeatAnswer { option_id: None, text: None, allow: Some(false), reason: "deny".into() }).unwrap();
        assert_eq!(parse_nav_keys(deny.as_deref().unwrap()), Some(vec!["Down", "Down", "Enter"]));

        // OMP Ask radio form preserves options and omits trailing Submit button.
        let ask_dump = concat!(
            "╭─ Ask ──────────────────────────────────────────────────╮\n",
            "│ Rollout strategy                                       │\n",
            "│ ❯ ◉ Canary                                             │\n",
            "│   ○ Full                                               │\n",
            "│                                                        │\n",
            "│   Submit                                               │\n",
            "╰────────────────────────────────────────────────────────╯\n",
        );
        let mut t_ask = TerminalScreen::new(60, 10, TerminalMode::ScreenDump);
        t_ask.feed_screen_dump(ask_dump.as_bytes());
        let qk = infer_questions(&t_ask.grid(), &handle());
        assert_eq!(qk.len(), 1);
        assert_eq!(qk[0].question_kind, QuestionKind::Information);
        assert_eq!(qk[0].options.len(), 2);
        assert_eq!(qk[0].options[0].label, "Canary");
        assert_eq!(qk[0].options[1].label, "Full");
        assert_eq!(qk[0].selected_option.as_deref(), Some("opt-1"));
    }

    #[test]
    fn idle_omp_welcome_tip_and_tool_card_are_not_open_questions() {
        let idle_dump = concat!(
            "  Tip: No native tool_calling? Inference provider botches parsing them?\n",
            "  PI_DIALECT=glm|kimi|anthropic rolls it locally for them!\n",
            "╭─── Running echo command ───────────────────────────────╮\n",
            "│   print(\"HELLO_V104\")                                  │\n",
            "╰────────────────────────────────────────────────────────╯\n",
            "╰─ \n",
        );
        let mut t = TerminalScreen::new(80, 10, TerminalMode::ScreenDump);
        t.feed_screen_dump(idle_dump.as_bytes());
        assert!(infer_questions(&t.grid(), &handle()).is_empty());
    }
}
