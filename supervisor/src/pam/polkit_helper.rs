//! polkit's root helper, the other end of [`super::start_polkit_conversation`] (ADR-0114).

use shared::debug;
use tokio::sync::mpsc::UnboundedSender;

use super::username_for;

/// systemd starts polkit's helper as root for each connection. It runs PAM and invokes
/// `AuthenticationAgentResponse3`, which polkitd accepts only from uid 0, so [`super::run_worker`] cannot.
/// It reads our uid and pid from the socket.
const POLKIT_HELPER_SOCKET: &str = "/run/polkit/agent-helper.socket";

/// libpolkit-agent's `polkitagentsession.c` protocol opens with the username and cookie lines.
/// Verified against polkit 127.
pub(super) async fn open_helper(
    uid: u32,
    cookie: &str,
) -> Result<(tokio::net::unix::OwnedReadHalf, tokio::net::unix::OwnedWriteHalf), String> {
    use tokio::io::AsyncWriteExt;
    let username = username_for(uid)?;
    let (reader, mut writer) = tokio::net::UnixStream::connect(POLKIT_HELPER_SOCKET)
        .await
        .map_err(|err| format!("could not connect to {POLKIT_HELPER_SOCKET}: {err}"))?
        .into_split();
    writer
        .write_all(format!("{username}\n{cookie}\n").as_bytes())
        .await
        .map_err(|err| format!("could not write to the polkit helper: {err}"))?;
    Ok((reader, writer))
}

/// Forwards the helper's lines as [`shared::PamMessage`]s until its verdict or EOF.
pub(super) async fn read_helper_lines(
    reader: impl tokio::io::AsyncRead + Unpin,
    frames: UnboundedSender<std::io::Result<shared::PamMessage>>,
) {
    use tokio::io::AsyncBufReadExt;
    let mut lines = tokio::io::BufReader::new(reader).lines();
    loop {
        let message = match lines.next_line().await {
            Ok(Some(line)) => match helper_message(&line) {
                Some(message) => Ok(message),
                None => {
                    debug!("polkit helper: {line}");
                    continue;
                }
            },
            Ok(None) => Err(std::io::Error::other("the helper closed without a verdict")),
            Err(err) => Err(err),
        };
        let last = !matches!(message, Ok(shared::PamMessage::Prompt { .. } | shared::PamMessage::Message { .. }));
        if frames.send(message).is_err() || last {
            return;
        }
    }
}

/// One helper line as the worker would have framed it. The helper `g_strescape`s each line;
/// libpolkit-agent undoes it with `g_strcompress` before parsing, and so does this.
fn helper_message(line: &str) -> Option<shared::PamMessage> {
    use shared::{PamMessage, PamNoticeKind};
    let line = unescape(line);
    let text = |prefix: &str| line.strip_prefix(prefix).map(|rest| rest.trim_prefix(' ').to_string());
    match line.as_str() {
        "SUCCESS" => return Some(PamMessage::Outcome(shared::PamOutcome::Success)),
        "FAILURE" => return Some(PamMessage::Outcome(shared::PamOutcome::AuthFailed)),
        _ => {}
    }
    if let Some(text) = text("PAM_PROMPT_ECHO_OFF") {
        Some(PamMessage::Prompt { text, echo: false })
    } else if let Some(text) = text("PAM_PROMPT_ECHO_ON") {
        Some(PamMessage::Prompt { text, echo: true })
    } else if let Some(text) = text("PAM_ERROR_MSG") {
        Some(PamMessage::Message { kind: PamNoticeKind::Error, text })
    } else {
        text("PAM_TEXT_INFO").map(|text| PamMessage::Message { kind: PamNoticeKind::Info, text })
    }
}

/// GLib's `g_strcompress`: C escapes and up to three octal digits, so a localized `Contraseña` and a
/// multi-line notice arrive as written.
fn unescape(line: &str) -> String {
    let mut out = Vec::with_capacity(line.len());
    let mut bytes = line.bytes().peekable();
    while let Some(byte) = bytes.next() {
        if byte != b'\\' {
            out.push(byte);
            continue;
        }
        match bytes.next() {
            Some(digit @ b'0'..=b'7') => {
                let mut value = u32::from(digit - b'0');
                for _ in 0..2 {
                    match bytes.next_if(|next| (b'0'..=b'7').contains(next)) {
                        Some(next) => value = value * 8 + u32::from(next - b'0'),
                        None => break,
                    }
                }
                out.push((value & 0xff) as u8);
            }
            Some(b'b') => out.push(0x08),
            Some(b'f') => out.push(0x0c),
            Some(b'n') => out.push(b'\n'),
            Some(b'r') => out.push(b'\r'),
            Some(b't') => out.push(b'\t'),
            Some(b'v') => out.push(0x0b),
            Some(other) => out.push(other),
            None => {}
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capabilities::test_support::within;

    #[test]
    fn helper_lines_are_unescaped_into_prompts_messages_and_verdicts() {
        use shared::{PamMessage, PamNoticeKind};
        for (line, want) in [
            (
                r"PAM_PROMPT_ECHO_OFF Contrase\303\261a: ",
                Some(PamMessage::Prompt { text: "Contraseña: ".into(), echo: false }),
            ),
            ("PAM_PROMPT_ECHO_ON Code:", Some(PamMessage::Prompt { text: "Code:".into(), echo: true })),
            (
                r"PAM_ERROR_MSG locked\nfor 10 minutes",
                Some(PamMessage::Message { kind: PamNoticeKind::Error, text: "locked\nfor 10 minutes".into() }),
            ),
            (
                r#"PAM_TEXT_INFO say \"hi\"\t\\"#,
                Some(PamMessage::Message { kind: PamNoticeKind::Info, text: "say \"hi\"\t\\".into() }),
            ),
            ("SUCCESS", Some(PamMessage::Outcome(shared::PamOutcome::Success))),
            ("FAILURE", Some(PamMessage::Outcome(shared::PamOutcome::AuthFailed))),
            ("SUCCESS but not quite", None),
        ] {
            assert_eq!(helper_message(line), want, "{line}");
        }
        assert_eq!(unescape(r"\b\f\r\v\101\7x\"), "\u{8}\u{c}\r\u{b}A\u{7}x");
    }

    #[tokio::test]
    async fn the_helper_s_lines_are_relayed_until_its_verdict() {
        let (ours, mut theirs) = tokio::io::duplex(256);
        tokio::io::AsyncWriteExt::write_all(&mut theirs, b"PAM_TEXT_INFO hi\nnoise\nFAILURE\nPAM_TEXT_INFO late\n")
            .await
            .unwrap();
        let (frames_tx, mut frames) = tokio::sync::mpsc::unbounded_channel();
        within(read_helper_lines(ours, frames_tx)).await;
        let info = shared::PamMessage::Message { kind: shared::PamNoticeKind::Info, text: "hi".into() };
        assert_eq!(frames.recv().await.unwrap().unwrap(), info);
        assert_eq!(frames.recv().await.unwrap().unwrap(), shared::PamMessage::Outcome(shared::PamOutcome::AuthFailed));
        assert!(frames.recv().await.is_none(), "nothing after the verdict");
    }
}
