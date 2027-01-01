//! omni — fzf-backed tmux navigation + scrollback capture.
//!
//!   omni windows   fuzzy-jump to any window across all sessions   (prefix b)
//!                  --session: only this session's windows          (prefix w)
//!   omni content   fuzzy-search this session: screen + scrollback  (prefix a)
//!                  --all: every session, not just this one         (prefix A)
//!   omni capture   this pane's scrollback, to read      (prefix j/J/P)
//!                  in a window, a popup or floating pane over the pane,
//!                  or the pane's own slot
//!
//! The `.tmux` bindings are one-liners that call these; the per-prompt env
//! snapshot that `capture` consumes stays in zsh (see zsh/omni.zsh).

mod env;
mod tmux;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand, ValueEnum};
use regex::bytes::Regex;
use std::io::Write;
use std::sync::OnceLock;

#[derive(Parser)]
#[command(name = "omni", about = "fzf-backed tmux navigation + capture")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Fuzzy-jump to any window across all sessions, or just this one's.
    Windows {
        /// Print the window list to stdout instead of launching fzf. Used by the
        /// picker's ctrl-x binding to refresh the list after killing a window.
        #[arg(long)]
        list: bool,
        /// Only windows with an alarm on them, each row led by its state:
        /// [!] bell, [✓]/[✗] command finished ok/failed, [~] stopped,
        /// [*] running, [.] armed but not yet tripped.
        /// The full list is what the picker shows without this; here the
        /// question is what you set an alarm on and whether it has gone off.
        #[arg(long)]
        alerts: bool,
        /// Only this session's windows, rather than every window on the server.
        #[arg(long)]
        session: bool,
    },
    /// Show or flip the window picker's order: visited (default), session or
    /// recency.
    /// The choice persists, so ctrl-g's reload comes back in the new order.
    Sort {
        /// Flip to the other order and print the new one.
        #[arg(long)]
        toggle: bool,
        /// Print the picker's full header line instead of just the mode.
        #[arg(long)]
        header: bool,
        /// Which picker's header to print. These have to be repeated here
        /// because ctrl-g re-renders the label through a *fresh* `omni sort`
        /// process: without them the label a narrowed picker came up with is
        /// replaced by the plain one on the first order toggle.
        #[arg(long)]
        alerts: bool,
        #[arg(long)]
        session: bool,
    },
    /// Fuzzy-search this session's windows — screen and scrollback — then switch.
    Content {
        /// Search every session's windows, not just the one you are in.
        ///
        /// `history` is kept as an alias because that is the flag baked into the
        /// `prefix A` binding of any tmux server started before the rename; a
        /// running server holds its bindings in memory, so dropping the old name
        /// would break that key until the config was reloaded.
        #[arg(long, alias = "history")]
        all: bool,
    },
    /// Render a pane for the picker preview (bottom-aligned shell / top TUI).
    Peek {
        /// The `session:index` window target (fzf field 1) to preview.
        target: String,
    },
    /// Kill a window, warning instead when it's the last one in its session.
    Kill {
        /// The `session:index` window target (fzf field 1) to kill.
        target: String,
    },
    /// Capture the current pane's scrollback and open it to read.
    ///
    /// Lands in a new window; with `tmux set -g @capture-overlay pane` in a
    /// pane swapped into the slot of the one it came from, with `float` in a
    /// floating pane over it (tmux 3.8), or with `on` in a popup pinned over
    /// it. In a Neovim overlay, D detaches the capture into its own window.
    Capture {
        /// Viewer for the captured text.
        #[arg(long, value_enum, default_value_t = Pager::Nvim)]
        pager: Pager,
    },
    /// Put a pane back after its in-place capture is read; run by the shell
    /// around the viewer, on quit or on the hangup any kill sends it.
    #[command(hide = true)]
    Restore {
        /// The pane the capture stood in for, parked meanwhile in a window of
        /// its own beside the one it came from.
        #[arg(long)]
        pane: String,
        /// The window the capture covered.
        #[arg(long)]
        window: String,
        /// The pane's neighbour in the window's pane order, when it had one.
        #[arg(long, conflicts_with = "before")]
        after: Option<String>,
        #[arg(long)]
        before: Option<String>,
        /// `#{window_layout}` at capture time, for when the slot is gone.
        #[arg(long)]
        layout: String,
        /// The captured text, and the viewer a promoted window reopens it in.
        #[arg(long)]
        path: String,
        #[arg(long, value_enum)]
        pager: Pager,
        /// The capture pane was killed, so its slot left the layout with it.
        #[arg(long)]
        killed: bool,
    },
}

#[derive(Copy, Clone, Debug, PartialEq, ValueEnum)]
enum Pager {
    /// nvim, colors preserved via baleia (prefix j)
    Nvim,
    /// less, colors preserved (prefix P)
    Less,
    /// nvim, no colors — plain text only (prefix J)
    Plain,
}

fn main() -> Result<()> {
    match Cli::parse().cmd {
        Cmd::Windows { list, alerts, session } => windows(list, alerts, session),
        Cmd::Sort { toggle, header, alerts, session } => {
            let mode = if toggle { toggle_order() } else { order_mode() };
            if header {
                println!("{}", picker_header(alerts, scope(session)?.as_deref()));
            } else {
                println!("{}", order_label(mode));
            }
            Ok(())
        }
        Cmd::Content { all } => content(all),
        Cmd::Peek { target } => peek(&target),
        Cmd::Kill { target } => kill_window(&target),
        Cmd::Capture { pager } => capture(pager),
        Cmd::Restore { pane, window, after, before, layout, path, pager, killed } => {
            let next = after.map(Next::After).or(before.map(Next::Before));
            let held = Held { pane, window, next, layout };
            restore(&held, &path, pager, killed)
        }
    }
}

/// Rows sorted most-recently-active first: `#{window_activity}` (epoch of last
/// activity) is prefixed as a numeric sort key, then stripped before fzf.
/// `--tiebreak=index` keeps that recency order when match scores tie.
///
/// `session` narrows the list to the session you are in — prefix w, next to
/// prefix b's whole-server list. Not a replacement for it: b is how you cross
/// sessions, and B is for when you already know the window is in this one and
/// the other 25 rows are just noise to type past.
fn windows(list: bool, alerts: bool, session: bool) -> Result<()> {
    let scope = scope(session)?;
    let input = window_list(alerts, scope.as_deref())?;

    // ctrl-x kills the highlighted window, then reloads via `omni windows --list`
    // so the row disappears without leaving the picker. `--list` prints exactly
    // the same rows this fn feeds fzf, so ordering/columns stay identical.
    if list {
        println!("{input}");
        return Ok(());
    }

    let exe = std::env::current_exe()
        .context("cannot resolve own path")?
        .to_string_lossy()
        .into_owned();
    // fzf's {N} is the Nth whitespace field of the row. That is the target in
    // the plain list, but --alerts prepends the state marker, so every binding
    // below has to reach one field further along — getting this wrong is silent:
    // `omni peek [*]` just fails and the preview pane stays blank.
    let tgt = if alerts { "{2}" } else { "{1}" };
    // `omni kill` guards the last-window case (would kill the session) with a
    // warning popup instead; the reload then refreshes the (maybe unchanged) list.
    // `mode` rides on every self-invocation below: without it ctrl-x and ctrl-g
    // would reload the *full* list from inside a narrowed view, dropping the
    // filter — and, for alerts, the state column — on the first keystroke. Every
    // flag that shapes the list has to be repeated here for the same reason,
    // which is why --session joins --alerts rather than being handled once.
    let mode = format!(
        "{}{}",
        if alerts { " --alerts" } else { "" },
        if session { " --session" } else { "" },
    );
    let kill = format!("--bind=ctrl-x:execute-silent({exe} kill {tgt})+reload({exe} windows --list{mode})");
    // `omni peek` renders the pane: shells bottom-aligned (recent output), but
    // alternate-screen TUIs (k9s/htop/less/nvim) top-down, since they paint from
    // the top and leave the bottom blank — a plain `tail` would show emptiness.
    let preview = format!("--preview={exe} peek {tgt}");
    // ctrl-g flips recency <-> session order. The mode is persisted, so the
    // reload it triggers (a fresh `omni windows --list`) comes back in the new
    // order, and transform-header re-renders the label so it names what you are
    // looking at rather than a fixed action.
    let order = format!(
        "--bind=ctrl-g:execute-silent({exe} sort --toggle)+reload({exe} windows --list{mode})+transform-list-label({exe} sort --header{mode})"
    );
    let header = format!("--list-label={}", picker_header(alerts, scope.as_deref()));

    if let Some(sel) = tmux::pick(
        &[
            "--tiebreak=index",
            &header,
            &order,
            &preview,
            "--preview-window=down,55%,border-top",
            &kill,
        ],
        input,
    )? {
        // {1} in fzf = first whitespace field, which in alerts mode is the state
        // marker rather than the target — so take the last field that looks like
        // one instead of blindly taking the first.
        if let Some(target) = sel.split_whitespace().find(|f| f.contains(':')) {
            tmux::run(["switch-client", "-t", target])?;
        }
    }
    Ok(())
}

/// Render a pane's visible screen for the picker preview. A normal shell is
/// bottom-aligned to the preview height (like `tail`) so the newest output and
/// prompt show. An alternate-screen TUI (k9s, htop, less, nvim — `alternate_on`)
/// is shown top-down as painted: those fill from the top and leave the bottom
/// blank, so a tail would slice the content off and preview an empty screen.
fn peek(target: &str) -> Result<()> {
    let raw = tmux::query_bytes(["capture-pane", "-ep", "-t", target])?;
    let alt = tmux::query(["display-message", "-p", "-t", target, "#{alternate_on}"])?;

    let out = if alt.trim() == "1" {
        raw
    } else {
        // Keep only the last FZF_PREVIEW_LINES lines (fzf exports the preview
        // height); operate on bytes so SGR color escapes survive intact.
        let n: usize = std::env::var("FZF_PREVIEW_LINES")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(40);
        let lines: Vec<&[u8]> = raw.split(|&b| b == b'\n').collect();
        let start = lines.len().saturating_sub(n);
        let mut out = Vec::new();
        for (i, line) in lines[start..].iter().enumerate() {
            if i > 0 {
                out.push(b'\n');
            }
            out.extend_from_slice(line);
        }
        out
    };
    std::io::stdout().write_all(&out)?;
    Ok(())
}

/// Kill `target`, unless it's the only window in its session — killing that
/// would take the whole session down, so instead pop up a warning and leave it.
fn kill_window(target: &str) -> Result<()> {
    let count: i64 = tmux::query(["display-message", "-p", "-t", target, "#{session_windows}"])?
        .trim()
        .parse()
        .unwrap_or(0);

    if count > 1 {
        return tmux::run(["kill-window", "-t", target]);
    }

    // Stacked warning popup (tmux ≥3.2) over the picker; `read` holds it open
    // until Enter, then it closes and control returns to the list.
    let body = format!(
        "printf '\\n  \\033[1;33m{target}\\033[0m is the only window in its session.\\n  \
         Killing it would kill the session — left untouched.\\n\\n  Press Enter to dismiss…'; \
         read -r _ </dev/tty"
    );
    tmux::run([
        "display-popup", "-E",
        "-T", " won't kill last window ",
        "-w", "60%", "-h", "30%",
        "sh", "-c", &body,
    ])
}

/// The session a picker is narrowed to, or `None` for the whole server.
///
/// `-t <session>` rather than a bare `list-windows`: the bare form resolves
/// "current session" through `$TMUX_PANE`, which a popup inherits from the
/// client's environment and which can point into a *different* session — it
/// silently lists the wrong session's windows. `#{client_session}` is resolved
/// from the client, not a pane target, so it names the session on screen.
fn scope(session: bool) -> Result<Option<String>> {
    if !session {
        return Ok(None);
    }
    let cur = current_window();
    let s = cur.split_once(':').map(|(s, _)| s).unwrap_or_default();
    if s.is_empty() {
        anyhow::bail!("cannot tell which session this client is on");
    }
    Ok(Some(s.to_string()))
}

/// The recency-ordered window rows fed to the picker (and re-emitted by
/// `windows --list` after a ctrl-x kill). Field 1 is `session:index`.
fn window_list(alerts: bool, scope: Option<&str>) -> Result<String> {
    // Columns are TAB-separated here and padded below. They used to be joined
    // with literal double spaces, which cannot be re-split reliably (a pane_title
    // may contain anything, including two spaces) and so could never be aligned.
    //
    // The alarm fields ride along at the END, past every displayed column, so
    // strip_sort_keys keeps working on the front of the row and only mark_alerts
    // has to know they exist. They cost nothing when unused: tmux fills them in
    // the same call either way.
    // `@seen` is the visit sequence the select hook stamps on a window; the
    // arithmetic wrapper turns a never-visited window's empty option into 0, so
    // every row carries a number the sort can read.
    const FMT: &str =
        "#{e|+:#{@seen},0} #{window_activity} #{session_last_attached} #{session_name}:#{window_index}\t#{window_name}\t\
         #{pane_title}\t[#{window_panes}p #{pane_current_command}]\t#{pane_current_path}\t\
         #{window_bell_flag}#{window_silence_flag}#{window_activity_flag}\t\
         #{monitor-activity}#{?#{monitor-silence},1,0}#{?@alert-cmd,1,0}\t#{@done}";
    let raw = match scope {
        Some(s) => tmux::query(["list-windows", "-t", s, "-F", FMT])?,
        None => tmux::query(["list-windows", "-a", "-F", FMT])?,
    };
    let body = strip_sort_keys(&raw, order_mode());
    Ok(align_columns(&if alerts { mark_alerts(&body) } else { drop_alarm_cols(&body) }))
}

/// The three trailing alarm columns are for mark_alerts, not for the eye.
fn drop_alarm_cols(body: &str) -> String {
    body.lines()
        .map(|l| {
            let mut cols: Vec<&str> = l.split('\t').collect();
            cols.truncate(cols.len().saturating_sub(3));
            cols.join("\t")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Keep only windows carrying an alarm, and lead each row with its state.
///
/// tmux raises the three flags itself — bell on a \a byte, activity on the first
/// byte of output under monitor-activity, silence once monitor-silence seconds
/// pass with none — and clears them when the window is selected. So this reads
/// the aftermath rather than watching anything.
///
/// Silence outranks activity because both flags stay raised once set: a window
/// that has stopped should say so rather than report the burst before it.
///
/// A window whose monitors are armed but which has raised nothing is `[.]`,
/// waiting. That state is not a tmux flag but an inference from the options, and
/// it is the one the status line cannot show — with no flag raised there is
/// nothing for its styling to hook onto, so an armed window looks exactly like
/// an unarmed one there. Which is most of why this mode is worth having.
///
/// `@done` is the exit status the OSC 133 hook records (12-alerts.conf), the
/// one fact the monitors cannot give, so it outranks them; only a bell beats it.
fn mark_alerts(body: &str) -> String {
    body.lines()
        .filter_map(|l| {
            let mut cols: Vec<&str> = l.split('\t').collect();
            let done = cols.pop()?;
            let armed = cols.pop()?;
            let flags = cols.pop()?;
            let mut f = flags.chars();
            let state = match (f.next(), f.next(), f.next()) {
                (Some('1'), _, _) => "[!]",
                _ if done == "0" => "[✓]",
                _ if !done.is_empty() => "[✗]",
                (_, Some('1'), _) => "[~]",
                (_, _, Some('1')) => "[*]",
                _ if armed.contains('1') => "[.]",
                _ => return None,
            };
            Some(std::iter::once(state).chain(cols).collect::<Vec<_>>().join("\t"))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Pad TAB-separated columns to a common width and join them with two spaces.
///
/// fzf reprints a row verbatim and lays a literal tab on the next 8-column stop,
/// so alignment has to be baked in rather than left to the terminal. The LAST
/// column is never padded: it runs free to the edge, and padding it would add
/// trailing whitespace to every row.
///
/// Width is counted in chars, not display cells, so a CJK or emoji pane_title
/// still nudges its row — the same approximation obp makes, and wrong only
/// for rows that already look unusual.
fn align_columns(body: &str) -> String {
    let rows: Vec<Vec<&str>> = body
        .lines()
        .filter(|l| !l.is_empty())
        .map(|l| l.split('\t').collect())
        .collect();
    if rows.is_empty() {
        return String::new();
    }
    let cols = rows.iter().map(Vec::len).max().unwrap_or(0);
    let mut w = vec![0usize; cols];
    for r in &rows {
        for (i, cell) in r.iter().enumerate() {
            if i + 1 < cols {
                w[i] = w[i].max(cell.chars().count());
            }
        }
    }
    rows.iter()
        .map(|r| {
            r.iter()
                .enumerate()
                .map(|(i, cell)| {
                    if i + 1 < r.len() {
                        let pad = w[i].saturating_sub(cell.chars().count());
                        format!("{cell}{}", " ".repeat(pad))
                    } else {
                        cell.to_string()
                    }
                })
                .collect::<Vec<_>>()
                .join("  ")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Each capture line becomes `session:index<TAB>lineno<TAB>content` so fzf can
/// match on content (`--with-nth=3..` hides the target + lineno) while still
/// recovering the target from field 1. Preview centers the matched line ({2}).
///
/// Every window is captured to the start of its scrollback (`-S -`); the preview
/// uses the same range so its line numbers stay aligned with {2}.
///
/// Enter switches to the window AND lands on the line — see jump_to_line. The
/// lineno rode along for the preview only and used to be dropped on selection,
/// which left you in the right window hunting for the row you had just picked.
///
/// **Scope is the only difference between the two keys.** `prefix a` searches
/// this session, `prefix A` (`--all`) every session, and both read the full
/// scrollback.
///
/// `a` used to search the viewport alone, which was fine while it also spanned
/// the server — but once it narrowed to one session the two limits multiplied and
/// it stopped being able to find anything: four windows' visible screens came to
/// 97 rows, against 105k for `A`. A session is a workspace (one repo, one
/// worktree, one machine), so the useful question there is not "what is on screen
/// in this session" but "what have I seen in this session" — the same question
/// `A` asks, over the part of the server you are actually working in. Hence one
/// capture range and one knob.
fn content(all: bool) -> Result<()> {
    // One call answers both questions: which session to search, and which window
    // to put first. Session names cannot contain ':' (tmux rejects it), so the
    // split is unambiguous.
    let cur = current_window();
    let sess = cur.split_once(':').map(|(s, _)| s).unwrap_or_default();

    // The visit stamp leads every row so one parser serves both pickers; content
    // is fixed to activity order and never reads it.
    const FMT: &str =
        "#{e|+:#{@seen},0} #{window_activity} #{session_last_attached} #{session_name}:#{window_index}";
    // For the session scope, `-t` is not decoration: a bare `list-windows`
    // resolves "current session" through `$TMUX_PANE`, which a popup inherits
    // from the client's environment and which can point into a *different*
    // session — that silently searches the wrong session's windows.
    // `#{client_session}` is resolved from the client rather than a pane target,
    // so it always names the session you are actually looking at.
    let ws = if all {
        tmux::query(["list-windows", "-a", "-F", FMT])?
    } else if sess.is_empty() {
        anyhow::bail!("cannot tell which session this client is on")
    } else {
        tmux::query(["list-windows", "-t", sess, "-F", FMT])?
    };
    // Content search always reads recency-first: it is "what did I just see?".
    // And the most recent thing you saw is the window you are on, which
    // `#{window_activity}` alone does not say — hence current_first. The second
    // sort key still earns its keep for `--all`, which spans sessions; within one
    // session it is constant, so activity ties there fall back to tmux's window
    // order, which is what you would guess anyway.
    let ordered = current_first(&strip_sort_keys(&ws, Order::Recency), &cur);

    // Capture from the start of scrollback; the preview must use the same range
    // or {2} lands on the wrong line.
    let cap = ["capture-pane", "-ep", "-S", "-", "-t"];
    let preview = "--preview=tmux capture-pane -ep -S - -t {1} | awk -v n={2} 'NR==n{print \"\\033[7m\" $0 \"\\033[0m\"; next}{print}'";

    let mut input = String::new();
    for t in ordered.lines() {
        let args: Vec<&str> = cap.iter().copied().chain([t]).collect();
        let pane = tmux::query(args).unwrap_or_default();
        input.push_str(&content_rows(t, &pane));
    }

    // Name the session on the border when that is the scope: a narrowed picker
    // is otherwise indistinguishable from a wide one, and "why is my other
    // window not in here?" is the first question it raises. `--all` spans every
    // session, so there is no one session to name and its label is the plain one
    // `prefix A` has always had.
    let label = if all {
        "--list-label= content · enter jump ".to_string()
    } else {
        format!("--list-label= content · {sess} · enter jump ")
    };

    if let Some(sel) = tmux::pick(
        &[
            "--tiebreak=index",
            "--delimiter=\t",
            "--with-nth=3..",
            // The rows come from `capture-pane -ep`, so they carry the panes' own
            // colour. Without this fzf prints the escapes as literal text and
            // matches against them too — a query spanning a colour change would
            // silently fail. With it, rows look like the screen they came from.
            "--ansi",
            &label,
            preview,
            // The +{2}-/2 offset centres the matched line in the preview; it has
            // to ride along with the new border-top, not be replaced by it.
            "--preview-window=down,55%,border-top,+{2}-/2",
        ],
        input,
    )? {
        let mut fields = sel.split('\t');
        if let Some(target) = fields.next() {
            tmux::run(["switch-client", "-t", target])?;
            if let Some(n) = fields.next().and_then(|s| s.trim().parse::<i64>().ok()) {
                jump_to_line(target, n)?;
            }
        }
    }
    Ok(())
}

/// One window's picker rows — `target<TAB>lineno<TAB>content` per captured line,
/// with the blank ones dropped.
///
/// A capture ends with the viewport, which is always `pane_height` lines, so
/// every window contributes its unused tail; a prompt that pads itself with a
/// blank line adds more throughout. On a real 32-window server that is 11,085 of
/// 116,670 rows — and it was 587 of 1531 back when only the viewport was read,
/// which is where this was first noticed. They cannot be matched (there is
/// nothing for fzf to score) and there is no reason to put the cursor on one, so
/// all they did was inflate the count and space the rows you actually read apart
/// by a screenful of nothing.
///
/// The lineno stays the line's position in the *capture*, not its position in
/// this list. The preview centres on it (`awk NR==n`) and jump_to_line converts
/// it into a copy-mode row, so renumbering after a dropped blank would put both
/// on the wrong line — which is why the filter comes after `enumerate` and never
/// before it. The preview keeps its blanks for the same reason: it is a picture
/// of the pane, and a pane has blank lines on it.
fn content_rows(target: &str, pane: &str) -> String {
    let mut out = String::new();
    for (i, line) in pane.lines().enumerate() {
        if is_blank(line) {
            continue;
        }
        out.push_str(&format!("{target}\t{}\t{line}\n", i + 1));
    }
    out
}

/// A captured line with nothing visible on it.
///
/// The cheap test first, since in practice nearly every blank row arrives as a
/// plain empty string. The regex is for the other case: `capture-pane -e` writes
/// out the pane's colour state as it changes, so a blank row can come through as
/// a couple of SGR sequences and no text — blank on screen, but not `""`.
fn is_blank(line: &str) -> bool {
    if line.trim().is_empty() {
        return true;
    }
    static ESC: OnceLock<regex::Regex> = OnceLock::new();
    let re = ESC.get_or_init(|| {
        regex::Regex::new(r"\x1b\[[0-9;:?]*[ -/]*[@-~]|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)|\x1b.")
            .expect("static regex")
    });
    re.replace_all(line, "").trim().is_empty()
}

/// The `session:index` the client is looking at — the window the picker's popup
/// is drawn over. Read as one format so it is the client's *current* window and
/// not whatever pane a stale `$TMUX_PANE` in the popup's environment points at;
/// tmux resolves the client first, which is what makes this safe.
///
/// Empty when tmux cannot say, which current_first reads as "no current window".
fn current_window() -> String {
    tmux::query(["display-message", "-p", "#{client_session}:#{window_index}"])
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

/// Hoist the current window to the front of the content order.
///
/// `#{window_activity}` is an *output* timestamp, not an attention one: a pane
/// running Claude Code or k9s restamps it every second, while the window you are
/// actually sitting in — nvim, a shell at a prompt — holds a constant one. So
/// recency ranks the chatty windows above the one in front of you: on a real
/// 32-window server the current window came sixth, behind five `claude`/`k9s`
/// windows. And because `--tiebreak=index` settles a score tie in favour of the
/// earlier row, a query matching text that also exists in one of those windows
/// jumped there instead — the content you were looking at losing to an identical
/// line somewhere else.
///
/// Searching what you can see has to land where you are, so the current window
/// goes first and everything else keeps its recency order.
///
/// A `cur` that is not in the list is dropped rather than prepended: tmux may
/// have said nothing, or the window may have gone between the two calls, and an
/// invented target would just be a row whose capture is empty.
fn current_first(ordered: &str, cur: &str) -> String {
    let mut rows: Vec<&str> = ordered.lines().collect();
    if let Some(i) = rows.iter().position(|l| *l == cur) {
        let row = rows.remove(i);
        rows.insert(0, row);
    }
    rows.join("\n")
}

/// Put the picked line under the cursor: copy-mode on the window's active pane,
/// scrolled so the line is on screen and the cursor on it.
///
/// copy-mode is the only way tmux can point at a line — a live pane has no
/// cursor to spare — and it is what the pane is for afterwards anyway: read the
/// line in place, `v`+motion then `y` to copy part of it, `q` to drop out.
///
/// The cursor is moved and nothing else. This used to end with `select-line`, to
/// reproduce the reverse-video row the preview showed, and that was the wrong
/// trade: it hands you copy-mode with a live line-wise selection, so the first
/// motion you make drags the selection with it instead of just moving, and
/// getting back to a clean cursor means finding `clear-selection` (Escape, in
/// the default vi table) rather than simply moving. A selection is something you
/// start on purpose; landing on a line is not that.
///
/// The pane target is the same `session:index` the row was captured from, so
/// tmux resolves it to that window's active pane, exactly as `capture` does.
fn jump_to_line(target: &str, n: i64) -> Result<()> {
    let disp = tmux::query([
        "display-message", "-p", "-t", target,
        "#{history_size} #{pane_height}",
    ])?;
    let mut it = disp.split_whitespace();
    let hist: i64 = it.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let height: i64 = it.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let (oy, row) = copy_position(hist, height, n);

    tmux::run(["copy-mode", "-t", target])?;
    // goto-line takes the scroll offset in lines-from-the-bottom, not a line
    // number, and it does NOT clamp a negative — window_copy_goto_line sends
    // anything < 0 to the top of the history instead, which is the wrong end of
    // the buffer. copy_position clamps, so nothing negative gets here.
    tmux::run(["send-keys", "-t", target, "-X", "goto-line", &oy.to_string()])?;
    // Scrolling moves the view, not the cursor, so place the cursor separately:
    // top-line pins it to the first visible row, then walk down to the hit. One
    // scroll plus at most a screenful of steps — reaching the line by cursor-up
    // alone would mean tens of thousands of steps through a deep scrollback.
    tmux::run(["send-keys", "-t", target, "-X", "top-line"])?;
    if row > 0 {
        tmux::run(["send-keys", "-t", target, "-X", "-N", &row.to_string(), "cursor-down"])?;
    }
    Ok(())
}

/// Where copy-mode has to sit for capture line `n` to be under the cursor:
/// `(scroll offset from the bottom, screen row from the top)`.
///
/// `capture-pane -S -` lays out `hist` scrollback lines and then the `height`
/// visible ones, so with the view scrolled `oy` lines off the bottom the top row
/// shows line `hist + 1 - oy` — invert that and the row of a line is
/// `line - hist - 1 + oy`.
///
/// Both clamps are load-bearing rather than defensive tidiness: `oy` past the
/// ends of the buffer is what goto-line mishandles, and a `row` from a capture
/// that no longer matches the pane (it scrolled, or cleared, between the capture
/// and Enter) would otherwise become a `send-keys -N <huge>` cursor walk.
/// Every row now comes from a `-S -` capture, so `n` is a position in the whole
/// buffer and there is no viewport-relative case to convert — the second half of
/// this function used to exist only for the viewport-only `prefix a`, which no
/// longer has a caller.
///
/// The hit is centred, so the lines either side of it come with it. A hit that
/// was already on screen gets moved too, which is the one thing lost with the
/// viewport mode: it used to leave the view alone so the line stayed exactly
/// where the picker showed it. The clamp still pins the last screenful, so the
/// bottom of the buffer does not scroll into empty space.
fn copy_position(hist: i64, height: i64, n: i64) -> (i64, i64) {
    let line = n;
    let centre = height / 2;
    let oy = (hist + 1 - line + centre).clamp(0, hist.max(0));
    let row = (line - hist - 1 + oy).clamp(0, (height - 1).max(0));
    (oy, row)
}

/// Capture scrollback, strip OSC-8 hyperlinks, re-apply the pane's exported env,
/// and open the result in nvim/less at the pane's current scroll position.
fn capture(pager: Pager) -> Result<()> {
    let dm = |fmt: &str| tmux::query(["display-message", "-p", fmt]);

    let disp = dm("#{history_size} #{scroll_position}")?;
    let mut it = disp.split_whitespace();
    let hist: i64 = it.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let scroll: Option<i64> = it.next().and_then(|s| s.parse().ok());

    let pos = format!("normal! {}Gzt", top_line(hist, scroll));

    let cwd = dm("#{pane_current_path}")?;
    let pane_id = dm("#{pane_id}")?;

    // plain mode drops color escapes (-p instead of -pe).
    let cap_flag = match pager {
        Pager::Plain => "-p",
        _ => "-pe",
    };
    let raw = tmux::query_bytes(["capture-pane", cap_flag, "-S", "-"])?;
    let cleaned = strip_osc8(&raw);

    let path = std::env::temp_dir().join(format!("tmux-pane.{}", std::process::id()));
    std::fs::File::create(&path)?.write_all(&cleaned)?;
    let path = path.to_string_lossy().into_owned();

    // Where the capture goes. pane and on both land it where the output was --
    // no window, no layout change -- and quitting puts you back exactly where
    // you were reading. Off, the default, is the window below.
    match landing() {
        Landing::Pane => return in_place(pager, &path, &pos, &cwd, &pane_id),
        Landing::Float => return floating(pager, &path, &pos, &cwd, &pane_id),
        Landing::Popup => {
            let geom = dm("#{pane_width} #{pane_height} #{pane_left} #{pane_top} #{window_id}")?;
            return overlay(pager, &path, &pos, &cwd, &pane_id, &geom);
        }
        Landing::Window => {}
    }

    // No `set nowrap`/`set number`: the capture window should read like the
    // editor you already configured. Forcing nowrap silently clipped the tail of
    // every full-width line, because the number gutter narrows the text area
    // below the pane width the content was captured at.
    let shell = viewer(pager, &path, &pos, "");

    let mut args: Vec<String> = vec!["new-window".into(), "-c".into(), cwd];
    for kv in env::records(&pane_id) {
        args.push("-e".into());
        args.push(kv);
    }
    args.push(shell);
    tmux::run(&args)
}

#[derive(Debug, PartialEq)]
enum Landing {
    Window,
    Popup,
    Pane,
    Float,
}

/// Where `@capture-overlay` says a capture lands.
///
/// A tmux option rather than a flag or a config file of omni's own: the keys are
/// declared in tmux.conf and `tmux set -g @capture-overlay pane` toggles it live
/// without touching a binding.
fn landing() -> Landing {
    parse_landing(&tmux::query(["show", "-gv", "@capture-overlay"]).unwrap_or_default())
}

/// `on` stays the popup it always meant, so a config written before `pane`
/// existed keeps what it asked for; anything unknown is the plain window.
fn parse_landing(v: &str) -> Landing {
    match v.trim() {
        "pane" => Landing::Pane,
        "float" => Landing::Float,
        "on" | "popup" => Landing::Popup,
        _ => Landing::Window,
    }
}

/// The pager command line, shared by every way a capture can be opened so they
/// cannot drift. `extra` carries the options only the popup wants.
///
/// Every string inside is a Lua long bracket or bare: the whole command is
/// wrapped in single quotes on its way through tmux, so a single quote anywhere
/// in here ends the argument early.
fn viewer(pager: Pager, path: &str, pos: &str, extra: &str) -> String {
    match pager {
        Pager::Less => format!("less -RN +G '{path}'"),
        Pager::Plain => format!("nvim -n {extra} -c '{pos}' '{path}'"),
        Pager::Nvim => format!(
            "nvim -n \
             -c 'lua pcall(function() require([[baleia]]).setup().once(0) end)' \
             {extra} -c '{pos}' '{path}'"
        ),
    }
}

/// Pane geometry for a popup that has to sit exactly on top of it.
struct Geom {
    w: String,
    h: String,
    x: String,
    y: String,
    win: String,
}

/// Parse `#{pane_width} #{pane_height} #{pane_left} #{pane_top} #{window_id}`.
/// Anything missing means no popup can be placed, so the caller falls back.
fn parse_geom(s: &str) -> Option<Geom> {
    let mut it = s.split_whitespace();
    let mut next = || it.next().filter(|f| !f.is_empty()).map(str::to_string);
    Some(Geom {
        w: next()?,
        h: next()?,
        x: next()?,
        y: next()?,
        win: next()?,
    })
}

/// A detached capture is terminal output, not a file: its line numbers say
/// nothing. setlocal, so a file opened from that nvim keeps the user's gutter.
const DETACHED_OPTS: &str = "-c 'setlocal nonumber norelativenumber'";

/// The `-c` options that make nvim look like the pane it is covering.
///
/// Every row and column of editor furniture shifts the text against the lines
/// underneath it, which is the one thing this mode cannot afford: no gutter, no
/// statusline, no cmdline. scrolloff is the subtle one -- with it set, `zt`
/// keeps context above the cursor and the view opens that many lines early.
///
/// D records the cursor line so the new window can reopen there. A popup
/// takes all client input, so nvim handles detach in the capture buffer.
fn overlay_opts(flag: &str) -> String {
    format!(
        "-c 'set laststatus=0 cmdheight=0 scrolloff=0' \
         -c 'setlocal nonumber norelativenumber signcolumn=no' \
         -c 'lua vim.keymap.set([[n]],[[D]],function() \
         vim.fn.writefile({{tostring(vim.fn.line([[.]]))}},[[{flag}]]) \
         vim.cmd([[qa!]]) end,{{buffer=true,desc=[[detach capture]]}})'"
    )
}

/// Open the capture in a popup pinned to the pane, and promote it to a window if
/// D asked for that.
///
/// -B is what makes the size exact: a bordered popup is two cells smaller each
/// way. -x/-y are client coordinates while pane_left/pane_top are window ones,
/// which agree only while the status line is at the bottom.
///
/// @capture marks the window for as long as the popup is up, so the status line
/// can say which window you are reading rather than living in (see
/// window-status-format). A flag, not a rename: the name goes on saying what is
/// running, and rename-window would turn automatic-rename off as a side effect.
fn overlay(
    pager: Pager,
    path: &str,
    pos: &str,
    cwd: &str,
    pane_id: &str,
    geom: &str,
) -> Result<()> {
    let Some(g) = parse_geom(geom) else {
        // No geometry, no popup: a window still shows the capture.
        let shell = viewer(pager, path, pos, "");
        let mut args: Vec<String> = vec!["new-window".into(), "-c".into(), cwd.into()];
        for kv in env::records(pane_id) {
            args.push("-e".into());
            args.push(kv);
        }
        args.push(shell);
        return tmux::run(&args);
    };

    let flag = format!("{path}.promote");
    let _ = std::fs::remove_file(&flag);

    let mut args: Vec<String> = vec![
        "display-popup".into(),
        "-B".into(),
        "-E".into(),
        "-d".into(),
        cwd.into(),
        "-w".into(),
        g.w,
        "-h".into(),
        g.h,
        "-x".into(),
        g.x,
        "-y".into(),
        g.y,
    ];
    for kv in env::records(pane_id) {
        args.push("-e".into());
        args.push(kv);
    }
    args.push(viewer(pager, path, pos, &overlay_opts(&flag)));

    mark(&g.win)?;
    // display-popup blocks until the popup closes, so the flag is unset and the
    // promotion decided once the reader has quit.
    let shown = tmux::run(&args);
    tmux::run(["set", "-wu", "-t", &g.win, "@capture"])?;
    shown?;
    promote_or_drop(pager, path, &g.win, cwd, pane_id)
}

/// The popup's view in a borderless floating pane over the pane (tmux 3.8): the
/// prefix and other panes stay live and nothing leaves the layout. -A keeps it
/// above a zoom; -W holds this process until it closes, then D is honoured.
fn floating(pager: Pager, path: &str, pos: &str, cwd: &str, pane_id: &str) -> Result<()> {
    let geom = tmux::query([
        "display-message", "-p", "-t", pane_id,
        "#{pane_width} #{pane_height} #{pane_left} #{pane_top} #{window_id}",
    ])?;
    let Some(g) = parse_geom(&geom) else {
        return overlay(pager, path, pos, cwd, pane_id, &geom);
    };
    let flag = format!("{path}.promote");
    let _ = std::fs::remove_file(&flag);

    let mut args: Vec<String> = vec![
        "new-pane".into(),
        "-W".into(),
        "-A".into(),
        "-B".into(),
        "none".into(),
        "-t".into(),
        pane_id.into(),
        "-c".into(),
        cwd.into(),
        "-x".into(),
        g.w,
        "-y".into(),
        g.h,
        "-X".into(),
        g.x,
        "-Y".into(),
        g.y,
    ];
    for kv in env::records(pane_id) {
        args.push("-e".into());
        args.push(kv);
    }
    args.push(viewer(pager, path, pos, &overlay_opts(&flag)));

    mark(&g.win)?;
    let shown = tmux::run(&args);
    tmux::run(["set", "-wu", "-t", &g.win, "@capture"])?;
    shown?;
    // Focus went to the capture; give it back to the pane it covered.
    if exists(pane_id) {
        let _ = tmux::run(["select-pane", "-t", pane_id]);
    }
    promote_or_drop(pager, path, &g.win, cwd, pane_id)
}

/// Set @capture on the window to its name as it stands, and return it. The
/// status line can show that instead of #W: with automatic-rename on, a
/// capture pane swapped in would otherwise rename the window after the viewer.
fn mark(win: &str) -> Result<String> {
    let name = tmux::query(["display-message", "-p", "-t", win, "#{window_name}"])?;
    tmux::run(["set", "-w", "-t", win, "@capture", &name])?;
    Ok(name)
}

/// After the reader quits: reopen the capture as a window if D asked for one,
/// else delete it -- nothing refers to the file any more. The window path keeps
/// its file on purpose, since the window still has it open.
fn promote_or_drop(pager: Pager, path: &str, win: &str, cwd: &str, pane_id: &str) -> Result<()> {
    let flag = format!("{path}.promote");
    let Ok(line) = std::fs::read_to_string(&flag) else {
        let _ = std::fs::remove_file(path);
        return Ok(());
    };
    let _ = std::fs::remove_file(&flag);

    // A window, not a split: the layout the capture came from is left exactly as
    // it was, and full width is never narrower than the pane the lines were
    // wrapped to, so nothing re-wraps. -a puts it beside the window it came from,
    // and the target must be a window id -- new-window refuses a pane one.
    let pos = format!("normal! {}Gzz", line.trim());
    let mut args: Vec<String> = vec!["new-window".into()];
    if exists(win) {
        args.extend(["-a".into(), "-t".into(), win.into()]);
    }
    args.extend(["-c".into(), cwd.into()]);
    for kv in env::records(pane_id) {
        args.push("-e".into());
        args.push(kv);
    }
    args.push(viewer(pager, path, &pos, DETACHED_OPTS));
    tmux::run(&args)
}

/// Does tmux still resolve this pane or window target?
fn exists(target: &str) -> bool {
    tmux::query(["display-message", "-p", "-t", target, "#{pane_id}"])
        .is_ok_and(|id| !id.is_empty())
}

/// Where a parked pane came from, and what puts it back: the slot itself while
/// the capture is in it, the layout once it is not.
struct Held {
    pane: String,
    window: String,
    next: Option<Next>,
    layout: String,
}

/// The pane a parked one sat beside, by id: an index would shift with
/// pane-base-index and with every pane closed meanwhile.
#[derive(Debug, PartialEq)]
enum Next {
    After(String),
    Before(String),
}

/// Where `pane` sits in a window's pane order: after the pane ahead of it, or
/// before the one behind it when it leads. None for a window's only pane.
fn neighbour(order: &[&str], pane: &str) -> Option<Next> {
    let i = order.iter().position(|p| *p == pane)?;
    match i {
        0 => order.get(1).map(|p| Next::Before(p.to_string())),
        _ => Some(Next::After(order[i - 1].to_string())),
    }
}

impl Held {
    /// The `omni restore` call that puts this pane back, quoted for `sh -c`.
    /// Nothing here can hold a single quote: ids, a layout (tmux 3.8 writes it
    /// as JSON, double quotes and all), a temp path and a pager name.
    fn restore_cmd(&self, exe: &str, path: &str, pager: Pager, killed: bool) -> String {
        let pager = pager.to_possible_value().map(|v| v.get_name().to_string());
        let next = match &self.next {
            Some(Next::After(id)) => format!(" --after '{id}'"),
            Some(Next::Before(id)) => format!(" --before '{id}'"),
            None => String::new(),
        };
        format!(
            "'{exe}' restore --pane '{}' --window '{}'{next} \
             --layout '{}' --path '{path}' --pager {}{}",
            self.pane,
            self.window,
            self.layout,
            pager.unwrap_or_default(),
            if killed { " --killed" } else { "" },
        )
    }
}

/// The shell run in the capture pane. It waits on `gate` until omni has swapped
/// it into place, so a viewer that dies at once cannot swap back first. A
/// function, not a trap string: the restore call is full of single quotes. The
/// trap has to exit, or the shell would carry on to the quit path after it.
fn capture_shell(gate: &str, viewer: &str, killed: &str, quit: &str) -> String {
    format!(
        "tmux wait-for '{gate}'; gone() {{ {killed}; exit; }}; trap gone HUP; \
         {viewer}; trap - HUP; {quit}"
    )
}

/// Open the capture in a real pane swapped into the slot of the one it came
/// from. Unlike the popup it takes no input from the client, so the prefix and
/// every other pane stay live while you read.
///
/// The pane is parked in a window right after its own, in the same session, so
/// alarms, #{session_name} and anything addressing it by session still hold.
/// That window is sized manually to the slot, so the pane is never resized,
/// and it closes itself once the pane is swapped back out of it. Killing the
/// capture -- pane, window or session -- hangs up the shell around the viewer,
/// whose trap puts the pane back by the layout saved here.
fn in_place(pager: Pager, path: &str, pos: &str, cwd: &str, pane_id: &str) -> Result<()> {
    let q = |fmt: &str| tmux::query(["display-message", "-p", "-t", pane_id, fmt]);
    let geom = q("#{pane_width} #{pane_height} #{window_id} #{window_layout}")?;
    let f: Vec<&str> = geom.split_whitespace().collect();
    let [w, h, win, layout] = f[..] else {
        let geom = q("#{pane_width} #{pane_height} #{pane_left} #{pane_top} #{window_id}")?;
        return overlay(pager, path, pos, cwd, pane_id, &geom);
    };
    let panes = tmux::query(["list-panes", "-t", win, "-F", "#{pane_id}"])?;
    let gate = format!("omni-capture-{}", std::process::id());
    let flag = format!("{path}.promote");
    let _ = std::fs::remove_file(&flag);

    let mut args: Vec<String> = vec![
        "new-window".into(),
        "-d".into(),
        "-a".into(),
        "-t".into(),
        win.into(),
        "-c".into(),
        cwd.into(),
        "-P".into(),
        "-F".into(),
        "#{window_id} #{pane_id}".into(),
    ];
    for kv in env::records(pane_id) {
        args.push("-e".into());
        args.push(kv);
    }
    let held = Held {
        pane: pane_id.into(),
        window: win.into(),
        next: neighbour(&panes.lines().collect::<Vec<_>>(), pane_id),
        layout: layout.into(),
    };
    let exe = std::env::current_exe()?.to_string_lossy().into_owned();
    args.push(capture_shell(
        &gate,
        &viewer(pager, path, pos, &overlay_opts(&flag)),
        &held.restore_cmd(&exe, path, pager, true),
        &held.restore_cmd(&exe, path, pager, false),
    ));
    let made = tmux::query(&args)?;
    let Some((parking, cap)) = made.split_once(' ') else {
        let _ = std::fs::remove_file(path);
        anyhow::bail!("tmux would not open the capture pane");
    };

    // Manual size first: the swap must find the parking window already the
    // slot's size, or the pane parked in it would be resized to the client.
    tmux::run(["set", "-w", "-t", parking, "window-size", "manual"])?;
    tmux::run(["resize-window", "-t", parking, "-x", w, "-y", h])?;
    // The parking window holds the live pane, so it carries the window's name.
    let name = mark(win)?;
    tmux::run(["set", "-w", "-t", parking, "@capture-held", &name])?;
    // -Z: a zoomed pane stays zoomed with the capture in its place.
    if !tmux::ok(["swap-pane", "-Z", "-s", cap, "-t", pane_id]) {
        // Nothing moved: drop the capture before its gate opens, so no trap
        // or restore ever runs for it.
        let _ = tmux::run(["kill-window", "-t", parking]);
        let _ = tmux::run(["set", "-wu", "-t", win, "@capture"]);
        let _ = std::fs::remove_file(path);
        anyhow::bail!("tmux would not swap the capture into place");
    }
    tmux::run(["wait-for", "-S", &gate])
}

/// Put a parked pane back where its capture stood, then promote or drop the
/// text.
fn restore(held: &Held, path: &str, pager: Pager, killed: bool) -> Result<()> {
    let _ = tmux::run(["set", "-wu", "-t", &held.window, "@capture"]);
    let here = tmux::query([
        "display-message", "-p", "-t", &held.pane, "#{window_id} #{pane_current_path}",
    ])
    .unwrap_or_default();
    // A parked pane knows its window, so its id never has to travel.
    let (parked, cwd) = here.split_once(' ').unwrap_or_default();
    if !exists(&held.pane) {
        // The pane ended while it was parked; there is nothing to put back.
        let _ = std::fs::remove_file(path);
        let _ = std::fs::remove_file(format!("{path}.promote"));
        return Ok(());
    }

    if !killed {
        // Run from inside the capture pane, which still holds the slot.
        let cap = std::env::var("TMUX_PANE").unwrap_or_default();
        tmux::run(["swap-pane", "-Z", "-s", &cap, "-t", &held.pane])?;
    } else if exists(&held.window) {
        // The slot went with the pane. Rejoin beside the same neighbour, so the
        // pane order matches the saved layout, then reapply that layout. If the
        // window changed shape meanwhile the layout no longer fits, and the pane
        // stays joined wherever tmux put it.
        let joined = match &held.next {
            Some(Next::After(id)) => tmux::ok(["join-pane", "-d", "-s", &held.pane, "-t", id]),
            Some(Next::Before(id)) => {
                tmux::ok(["join-pane", "-d", "-b", "-s", &held.pane, "-t", id])
            }
            None => false,
        };
        if !joined {
            tmux::run(["join-pane", "-d", "-s", &held.pane, "-t", &held.window])?;
        }
        let _ = tmux::run(["select-layout", "-t", &held.window, &held.layout]);
        tmux::run(["select-pane", "-t", &held.pane])?;
    } else {
        // The window went with the capture. The parking window already sits
        // where it was, so it simply stops being one and takes over.
        let _ = tmux::run(["set", "-wu", "-t", parked, "window-size"]);
        let _ = tmux::run(["set", "-wu", "-t", parked, "@capture-held"]);
        return promote_or_drop(pager, path, parked, cwd, &held.pane);
    }
    promote_or_drop(pager, path, &held.window, cwd, &held.pane)
}

/// The buffer line a capture should open on: the pane's first visible line, so
/// the new window shows what the pane shows.
///
/// `capture-pane -S -` lays out `history_size` scrollback lines and then the
/// visible screen, so that line is `history_size + 1` — less `scroll_position`
/// (lines-from-bottom) when copy-mode has scrolled up.
///
/// Anchoring the *top* matters even when the pane isn't scrolled. Capture used to
/// fall back to `G`, which parks the cursor on the last line and relies on
/// 'nowrap' for that final screenful to match the pane; once lines wrap, a
/// screenful of display rows covers fewer buffer lines, so the bottom stops being
/// a reliable anchor and the pane's own view scrolls off the top.
fn top_line(hist: i64, scroll: Option<i64>) -> i64 {
    let top = match scroll {
        // scroll_position is 0 (or absent) unless copy-mode has scrolled up.
        Some(sp) if sp > 0 => hist + 1 - sp,
        _ => hist + 1,
    };
    top.max(1)
}

/// Split lines of `"<activity> <rest>"`, sort by activity descending, and return
/// the `<rest>` lines joined — the recency-ordered input for fzf.
/// Which order the window picker is showing. Persisted, because ctrl-g reloads
/// through a fresh `omni windows --list` process — a mode held inside fzf would
/// not survive the reload it triggers.
#[derive(Clone, Copy, PartialEq)]
pub enum Order {
    /// Most recently active first: which window last made output.
    Recency,
    /// Last *visited* first, stamped by the select hook. The default: it
    /// answers "where was I?" truthfully, which recency cannot: a chatty pane
    /// restamps `#{window_activity}` and outranks the window you were reading.
    Visited,
    /// tmux's own order — session name, then window index. Stable and
    /// predictable, which is what you want when you know the name you are after.
    Session,
}

pub fn order_label(o: Order) -> &'static str {
    match o {
        Order::Recency => "recency",
        Order::Visited => "visited",
        Order::Session => "session",
    }
}

/// The window picker's one header line: active order first, then the keys.
pub fn windows_header() -> String {
    format!(
        " {} · enter jump · ctrl-g order · ctrl-x kill ",
        order_label(order_mode())
    )
}

/// The alerts view's header. Same keys, different subject — and it names the
/// markers, since [.] for "armed, nothing yet" is not guessable.
pub fn alerts_header() -> String {
    format!(
        " alerts · {} · [!] bell [✓] done [✗] failed [~] stopped [*] running \
         [.] waiting · enter jump ",
        order_label(order_mode())
    )
}

/// The label a window picker wears, for whichever view it is showing.
///
/// The session name leads when the list is narrowed to one, because that is the
/// only thing distinguishing prefix w's picker from prefix b's — same columns,
/// same keys, same preview, fewer rows. Without it the two are indistinguishable
/// on screen and you cannot tell whether a window is missing or merely elsewhere.
///
/// One function rather than three call sites choosing between them: ctrl-g
/// re-renders this through a fresh process, so every view has to be reachable
/// from flags alone.
pub fn picker_header(alerts: bool, scope: Option<&str>) -> String {
    let base = if alerts { alerts_header() } else { windows_header() };
    match scope {
        Some(s) => format!(" {s} ·{base}"),
        None => base,
    }
}

fn order_path() -> String {
    let tmp = std::env::var("TMPDIR")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "/tmp".into());
    format!("{}/omni.order", tmp.trim_end_matches('/'))
}

pub fn order_mode() -> Order {
    order_from(std::fs::read_to_string(order_path()).as_deref().ok())
}

/// The order a persisted word names; nothing on disk, or a word this build
/// does not know, reads as the default.
fn order_from(word: Option<&str>) -> Order {
    match word.map(str::trim) {
        Some("session") => Order::Session,
        Some("recency") => Order::Recency,
        _ => Order::Visited,
    }
}

/// ctrl-g cycles the three orders. Visited sits next to recency because it is
/// the same question asked properly — both mean "where was I?", but one times
/// output and the other times attention, so you reach for it when recency lies.
pub fn toggle_order() -> Order {
    let next = match order_mode() {
        Order::Recency => Order::Visited,
        Order::Visited => Order::Session,
        Order::Session => Order::Recency,
    };
    let _ = std::fs::write(order_path(), order_label(next));
    next
}

/// Strip the two leading numeric sort keys, ordering rows by `mode`.
///
/// Two keys, not one, because `#{window_activity}` alone ties constantly: any
/// pane running an animated TUI (a Claude Code spinner, k9s) bumps its activity
/// every second, so a dozen windows share the same timestamp and the sort — being
/// stable — silently degenerates to tmux's listing order. The session's
/// last-attached time breaks those ties, so windows in the session you were
/// actually in come first.
///
/// Three keys now, the visit stamp first: visited order leads with it and falls
/// back to the same recency pair, so a window never visited still lands
/// somewhere sensible — and a server that has stamped nothing reads as recency.
fn strip_sort_keys(raw: &str, mode: Order) -> String {
    let mut rows: Vec<(i64, i64, i64, &str)> = raw
        .lines()
        .filter(|l| !l.is_empty())
        .map(|l| {
            let (v, rest) = l.split_once(' ').unwrap_or(("0", l));
            let (a, rest) = rest.split_once(' ').unwrap_or(("0", rest));
            let (b, rest) = rest.split_once(' ').unwrap_or(("0", rest));
            (v.parse().unwrap_or(0), a.parse().unwrap_or(0), b.parse().unwrap_or(0), rest)
        })
        .collect();
    // Session order is tmux's own listing order, so leave it alone; the other
    // two reorder. All three drop the keys.
    match mode {
        Order::Recency => rows.sort_by(|x, y| y.1.cmp(&x.1).then_with(|| y.2.cmp(&x.2))),
        Order::Visited => rows.sort_by(|x, y| {
            y.0.cmp(&x.0).then_with(|| y.1.cmp(&x.1)).then_with(|| y.2.cmp(&x.2))
        }),
        Order::Session => {}
    }
    rows.into_iter()
        .map(|(_, _, _, r)| r)
        .collect::<Vec<_>>()
        .join("\n")
}

/// Remove OSC-8 hyperlink sequences (ESC ]8; … BEL|ESC\) so viewers that only
/// understand SGR color escapes don't render literal "]8;…" artifacts.
fn strip_osc8(bytes: &[u8]) -> Vec<u8> {
    let re = Regex::new(r"\x1b\]8;.*?(?:\x07|\x1b\\)").unwrap();
    re.replace_all(bytes, &b""[..]).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn osc8_stripped_both_terminators_sgr_kept() {
        // BEL-terminated and ESC\-terminated hyperlinks, with an SGR color that
        // must survive (viewers understand SGR, not OSC-8).
        let input = b"\x1b]8;;file:///a\x07link\x1b]8;;\x07 \x1b[31mred\x1b[0m \x1b]8;;http://x\x1b\\y\x1b]8;;\x1b\\";
        let out = strip_osc8(input);
        assert_eq!(out, b"link \x1b[31mred\x1b[0m y".to_vec());
    }

    #[test]
    fn alerts_keep_only_alarmed_rows_and_lead_with_state() {
        // flags column is bell/silence/activity; armed is monitor-a/monitor-s/
        // @alert-cmd; the last is @done.
        let body = "\
a:1\tzsh\ttitle\t[1p zsh]\t/p\t100\t000\t\n\
a:2\tzsh\ttitle\t[1p zsh]\t/p\t010\t010\t\n\
a:3\tzsh\ttitle\t[1p zsh]\t/p\t001\t100\t\n\
a:4\tzsh\ttitle\t[1p zsh]\t/p\t000\t010\t\n\
a:5\tzsh\ttitle\t[1p zsh]\t/p\t000\t000\t";
        let out = mark_alerts(body);
        let states: Vec<&str> = out.lines().map(|l| l.split('\t').next().unwrap()).collect();
        // a:5 is neither flagged nor armed and is gone; the rest lead with state.
        assert_eq!(states, ["[!]", "[~]", "[*]", "[.]"]);
        // The displayed columns survive untouched, alarm columns stripped.
        assert_eq!(out.lines().next().unwrap(), "[!]\ta:1\tzsh\ttitle\t[1p zsh]\t/p");
    }

    #[test]
    fn silence_outranks_activity_when_both_flags_stand() {
        // Both raised: the window has stopped, which is the newer fact.
        let body = "a:1\tzsh\tt\t[1p zsh]\t/p\t011\t110\t";
        assert!(mark_alerts(body).starts_with("[~]"));
    }

    #[test]
    fn finished_command_outranks_monitors_but_not_a_bell() {
        let row = |flags: &str, done: &str| {
            format!("a:1\tzsh\tt\t[1p zsh]\t/p\t{flags}\t000\t{done}")
        };
        assert!(mark_alerts(&row("011", "0")).starts_with("[✓]"));
        assert!(mark_alerts(&row("010", "2")).starts_with("[✗]"));
        assert!(mark_alerts(&row("000", "130")).starts_with("[✗]"));
        assert!(mark_alerts(&row("100", "0")).starts_with("[!]"));
    }

    #[test]
    fn pending_command_alert_counts_as_armed() {
        let body = "a:1\tzsh\tt\t[1p zsh]\t/p\t000\t001\t";
        assert!(mark_alerts(body).starts_with("[.]"));
    }

    #[test]
    fn plain_mode_drops_the_alarm_columns() {
        let body = "a:1\tzsh\tt\t[1p zsh]\t/p\t000\t000\t0";
        assert_eq!(drop_alarm_cols(body), "a:1\tzsh\tt\t[1p zsh]\t/p");
    }

    #[test]
    fn osc8_noop_when_absent() {
        assert_eq!(strip_osc8(b"plain text"), b"plain text".to_vec());
    }

    #[test]
    fn top_line_follows_pane_view() {
        // Not scrolled: first line of the visible screen, not the end of the file.
        assert_eq!(top_line(398, None), 399);
        assert_eq!(top_line(398, Some(0)), 399);
        // Scrolled up 90 lines in copy-mode.
        assert_eq!(top_line(398, Some(90)), 309);
        // Scrolled to the very top, and past it — never below line 1.
        assert_eq!(top_line(398, Some(398)), 1);
        assert_eq!(top_line(398, Some(500)), 1);
        // Empty history: the whole capture is the visible screen.
        assert_eq!(top_line(0, None), 1);
    }

    #[test]
    fn every_pager_opens_the_same_file_at_the_same_line() {
        // The window and the popup share this builder so they cannot drift into
        // opening the capture two different ways.
        let pos = "normal! 399Gzt";
        for p in [Pager::Nvim, Pager::Plain] {
            let cmd = viewer(p, "/tmp/cap", pos, "");
            assert!(cmd.contains("'/tmp/cap'"), "{cmd}");
            assert!(cmd.contains(&format!("-c '{pos}'")), "{cmd}");
        }
        // Colour is the whole difference between the two nvim pagers.
        assert!(viewer(Pager::Nvim, "/tmp/cap", pos, "").contains("baleia"));
        assert!(!viewer(Pager::Plain, "/tmp/cap", pos, "").contains("baleia"));
        // less has no -c to give, so the overlay's options are dropped rather
        // than pasted somewhere they would be read as filenames.
        let less = viewer(Pager::Less, "/tmp/cap", pos, &overlay_opts("/tmp/cap.promote"));
        assert_eq!(less, "less -RN +G '/tmp/cap'");
    }

    #[test]
    fn overlay_detaches_with_d_and_leaves_paste_before_alone() {
        let opts = overlay_opts("/tmp/cap.promote");
        assert!(opts.contains("vim.keymap.set([[n]],[[D]],"), "{opts}");
        assert!(!opts.contains("[[P]]"), "{opts}");
    }

    #[test]
    fn a_detached_capture_has_no_line_numbers() {
        for p in [Pager::Nvim, Pager::Plain] {
            let cmd = viewer(p, "/tmp/cap", "normal! 7Gzz", DETACHED_OPTS);
            assert!(
                cmd.contains("-c 'setlocal nonumber norelativenumber'"),
                "{cmd}"
            );
        }
    }

    #[test]
    fn the_overlay_options_survive_the_trip_through_tmux_quoting() {
        // The command is wrapped in single quotes on its way through tmux, so a
        // single quote anywhere inside ends the argument early and the rest of
        // the mapping lands in the shell. Every string here is a Lua long
        // bracket for that reason; this is the test that keeps it that way.
        let opts = overlay_opts("/tmp/cap.promote");
        let inside: String = opts
            .split(" -c '")
            .skip(1)
            .map(|chunk| chunk.rsplit_once('\'').map(|(body, _)| body).unwrap_or(chunk))
            .collect();
        assert!(!inside.contains('\''), "single quote inside a -c body: {inside}");
        assert!(opts.contains("[[/tmp/cap.promote]]"), "{opts}");
    }

    #[test]
    fn the_overlay_strips_the_furniture_that_would_shift_the_text() {
        // Each of these moves the capture against the pane it is drawn over:
        // two gutters sideways, a statusline and cmdline upward, and scrolloff
        // opens the view early because zt keeps context above the cursor.
        let opts = overlay_opts("/tmp/f");
        for needed in [
            "nonumber",
            "norelativenumber",
            "signcolumn=no",
            "laststatus=0",
            "cmdheight=0",
            "scrolloff=0",
        ] {
            assert!(opts.contains(needed), "overlay lost {needed}: {opts}");
        }
    }

    #[test]
    fn on_keeps_meaning_the_popup_and_pane_is_its_own_landing() {
        assert_eq!(parse_landing("pane\n"), Landing::Pane);
        assert_eq!(parse_landing("float"), Landing::Float);
        assert_eq!(parse_landing("on"), Landing::Popup);
        assert_eq!(parse_landing("popup"), Landing::Popup);
        assert_eq!(parse_landing("off"), Landing::Window);
        assert_eq!(parse_landing(""), Landing::Window);
    }

    #[test]
    fn the_restore_call_carries_everything_and_quotes_nothing_twice() {
        let held = Held {
            pane: "%2".into(),
            window: "@1".into(),
            next: Some(Next::After("%1".into())),
            layout: r#"{"V":2,"L":{"t":"p","w":120,"h":40,"I":"%2"}}"#.into(),
        };
        let cmd = held.restore_cmd("/bin/omni", "/tmp/cap", Pager::Plain, false);
        // The trap's copy is the same call, told the slot went with the pane.
        let killed = held.restore_cmd("/bin/omni", "/tmp/cap", Pager::Nvim, true);
        assert!(killed.ends_with("--pager nvim --killed"), "{killed}");
        // Through a real shell, every value arrives as one argument, intact.
        let script = format!(
            "f() {{ for a; do printf '%s\\n' \"$a\"; done; }}; {}",
            cmd.replacen("'/bin/omni'", "f", 1)
        );
        let out = std::process::Command::new("sh").args(["-c", &script]).output();
        let args = String::from_utf8(out.expect("sh").stdout).expect("utf-8");
        let want = [
            "restore", "--pane", "%2", "--window", "@1", "--after", "%1",
            "--layout", &held.layout, "--path", "/tmp/cap", "--pager", "plain",
        ];
        assert_eq!(args.lines().collect::<Vec<_>>(), want);
    }

    #[test]
    fn the_viewer_waits_for_the_swap_and_a_kill_never_falls_through() {
        let sh = capture_shell("g1", "nvim f", "omni restore --killed", "omni restore");
        let gate = sh.find("tmux wait-for 'g1'").expect("gate");
        let trap = sh.find("trap gone HUP").expect("trap");
        let view = sh.find("nvim f").expect("viewer");
        assert!(gate < trap && trap < view, "{sh}");
        assert!(sh.contains("gone() { omni restore --killed; exit; }"), "{sh}");
    }

    #[test]
    fn a_held_pane_remembers_its_neighbour_by_id() {
        let order = ["%4", "%2", "%9"];
        assert_eq!(neighbour(&order, "%2"), Some(Next::After("%4".into())));
        assert_eq!(neighbour(&order, "%9"), Some(Next::After("%2".into())));
        // Leading the window, it goes back in front of the pane behind it.
        assert_eq!(neighbour(&order, "%4"), Some(Next::Before("%2".into())));
        // Alone, there is no one to stand beside: it returns as a window.
        assert_eq!(neighbour(&["%4"], "%4"), None);
        assert_eq!(neighbour(&order, "%7"), None);
    }

    #[test]
    fn geometry_is_all_five_fields_or_none_of_them() {
        let g = parse_geom("80 24 0 0 @3").expect("five fields");
        assert_eq!((g.w, g.h, g.x, g.y, g.win), ("80".into(), "24".into(),
            "0".into(), "0".into(), "@3".into()));
        // A short answer means tmux could not resolve the pane; the caller opens
        // a window instead of placing a popup at a guessed size.
        assert!(parse_geom("80 24 0 0").is_none());
        assert!(parse_geom("").is_none());
    }

    // The numbers below were read off a real pane (tmux 3.6a, hist 278,
    // height 24, `seq 1 300` in the scrollback): position copy-mode this way and
    // #{copy_cursor_line} is the content of capture line n, for every n.
    #[test]
    fn a_hit_is_centred_and_the_row_follows_the_scroll() {
        assert_eq!(copy_position(278, 24, 151), (140, 12));
        assert_eq!(copy_position(278, 24, 100), (191, 12));
    }

    #[test]
    fn both_ends_clamp_the_scroll_and_spend_the_rest_on_the_row() {
        // Top of the history: there is nothing left to scroll, so the row
        // absorbs what centring asked for.
        assert_eq!(copy_position(278, 24, 2), (278, 1));
        assert_eq!(copy_position(278, 24, 13), (278, 12));
        // Last screenful: same at the other end — oy bottoms out at 0 and the
        // cursor walks down instead. These are the rows a viewport hit lands on
        // now that there is no viewport-only mode to leave the view alone.
        assert_eq!(copy_position(278, 24, 295), (0, 16));
        assert_eq!(copy_position(278, 24, 302), (0, 23));
    }

    #[test]
    fn a_line_past_the_capture_cannot_become_a_giant_cursor_walk() {
        // Stale capture (the pane scrolled or cleared before Enter): land on the
        // last row rather than sending `-N 9998` cursor-down.
        assert_eq!(copy_position(0, 24, 9_999), (0, 23));
        // And an empty pane has no row to land on, but must not go negative.
        assert_eq!(copy_position(0, 0, 1), (0, 0));
    }

    #[test]
    fn align_pads_every_column_but_the_last() {
        let body = "a\tlong-window\tx\nbbbb\tw\tyy";
        let out = align_columns(body);
        // col0 padded to 4 ("bbbb"), col1 to 11 ("long-window"), col2 free.
        assert_eq!(out, "a     long-window  x\nbbbb  w            yy");
        // no row ends in whitespace
        for line in out.lines() {
            assert_eq!(line, line.trim_end(), "trailing space on: {line:?}");
        }
    }

    #[test]
    fn align_keeps_first_field_a_clean_target_for_fzf() {
        // fzf's {1} is the first WHITESPACE field; padding must not glue the
        // pane target to the next column.
        let out = align_columns("s:1\tzsh\tp\nlonger-session:12\tnvim\tq");
        let first = out.lines().next().unwrap().split_whitespace().next().unwrap();
        assert_eq!(first, "s:1");
    }

    #[test]
    fn align_survives_a_row_with_fewer_columns() {
        let out = align_columns("a\tb\tc\nsolo");
        assert_eq!(out.lines().count(), 2);
        assert!(out.lines().any(|l| l == "solo"));
    }

    #[test]
    fn blank_rows_go_but_the_line_numbers_stay() {
        // The invariant that matters: the lineno is the line's place in the
        // capture, so the preview's `awk NR==n` and jump_to_line's copy-mode row
        // still point at it. Dropping line 2 must not renumber line 4 to 3.
        let pane = "alpha\n\n   \nbravo\n\ncharlie";
        assert_eq!(
            content_rows("s:1", pane),
            "s:1\t1\talpha\ns:1\t4\tbravo\ns:1\t6\tcharlie\n"
        );
    }

    #[test]
    fn a_row_of_nothing_but_escapes_is_blank_too() {
        // capture-pane -e re-emits the pane's colour state, so a blank row can
        // arrive as SGR sequences and no text. Coloured *text* obviously stays.
        assert!(is_blank("\x1b[39m\x1b[49m"));
        assert!(is_blank("\x1b[0m   \x1b[K"));
        assert!(!is_blank("\x1b[31mred\x1b[0m"));
        let pane = "\x1b[39m\x1b[49m\n\x1b[31mred\x1b[0m";
        assert_eq!(content_rows("s:1", pane), "s:1\t2\t\x1b[31mred\x1b[0m\n");
    }

    #[test]
    fn an_all_blank_pane_contributes_no_rows() {
        // An untouched window is not worth a single row, let alone a screenful.
        assert_eq!(content_rows("s:1", "\n\n\n"), "");
        assert_eq!(content_rows("s:1", ""), "");
    }

    #[test]
    fn a_narrowed_picker_names_its_session_first() {
        // prefix w's picker is prefix b's with fewer rows — identical columns,
        // keys and preview — so the session name is the only thing on screen
        // that says which one you are looking at. It leads, and the rest of the
        // label survives underneath it whichever view is narrowed.
        let wide = picker_header(false, None);
        let narrow = picker_header(false, Some("cosmos-sonet"));
        assert!(narrow.starts_with(" cosmos-sonet ·"), "got {narrow:?}");
        assert!(narrow.ends_with(&wide), "base label lost: {narrow:?}");

        let alerts = picker_header(true, Some("rc"));
        assert!(alerts.starts_with(" rc ·"), "got {alerts:?}");
        assert!(alerts.contains("[!] bell"), "alerts markers lost: {alerts:?}");
    }

    #[test]
    fn the_window_you_are_on_leads_the_content_order() {
        // The real shape of the bug: every window ahead of the current one is a
        // Claude/k9s pane restamping its activity every second, so "recency"
        // buried the window in front of you and an identical line in one of them
        // won the tiebreak.
        let ordered = "rc:2\ncosmos-main:2\nmisc:2\nagents:1\nagents:2\nbtw:1";
        assert_eq!(
            current_first(ordered, "agents:2"),
            "agents:2\nrc:2\ncosmos-main:2\nmisc:2\nagents:1\nbtw:1"
        );
    }

    #[test]
    fn an_unknown_current_window_is_never_invented() {
        // tmux said nothing, or the window went between the two calls: leave the
        // order alone rather than adding a target that captures nothing.
        let ordered = "rc:2\nbtw:1";
        assert_eq!(current_first(ordered, ""), ordered);
        assert_eq!(current_first(ordered, "gone:9"), ordered);
        assert_eq!(current_first("", "rc:2"), "");
    }

    #[test]
    fn a_current_window_already_first_stays_put() {
        // Idempotent, so the hoist cannot reorder what recency already got right.
        let ordered = "rc:2\nbtw:1";
        assert_eq!(current_first(ordered, "rc:2"), ordered);
    }

    #[test]
    fn hoisting_matches_on_the_whole_target_not_a_prefix() {
        // `agents:1` must not be mistaken for `agents:12`, and a session whose
        // name is a prefix of another must not be either.
        let ordered = "agents:12\nagents:1\ncosmos:1\ncosmos-main:1";
        assert_eq!(
            current_first(ordered, "agents:1"),
            "agents:1\nagents:12\ncosmos:1\ncosmos-main:1"
        );
        assert_eq!(
            current_first(ordered, "cosmos:1"),
            "cosmos:1\nagents:12\nagents:1\ncosmos-main:1"
        );
    }

    #[test]
    fn recency_is_descending_and_strips_every_key() {
        // Rows are `<visit stamp> <activity> <last attached> <rest>`.
        let raw = "0 100 1 alpha\n0 300 1 gamma\n0 200 1 beta\n";
        assert_eq!(strip_sort_keys(raw, Order::Recency), "gamma\nbeta\nalpha");
    }

    #[test]
    fn session_last_attached_breaks_an_activity_tie() {
        // The case that matters in practice: animated panes (a Claude spinner,
        // k9s) all stamp the same activity second, so the first key ties and the
        // session you were last in has to decide.
        let raw = "0 500 10 old-session\n0 500 90 recent-session\n0 500 50 mid-session\n";
        assert_eq!(
            strip_sort_keys(raw, Order::Recency),
            "recent-session\nmid-session\nold-session"
        );
    }

    #[test]
    fn session_order_keeps_tmux_listing_order_and_still_strips_keys() {
        let raw = "0 100 1 alpha\n0 300 9 gamma\n0 200 5 beta\n";
        assert_eq!(strip_sort_keys(raw, Order::Session), "alpha\ngamma\nbeta");
    }

    #[test]
    fn a_missing_key_degrades_without_eating_the_row() {
        // Defensive: a short line must still yield its content, not swallow it.
        assert_eq!(strip_sort_keys("100 alpha\n", Order::Recency), "alpha");
    }

    #[test]
    fn visited_ranks_by_attention_not_by_the_last_attached_session() {
        // The complaint this order exists for: recency puts every window of the
        // session you last attached on top (b: and c: here, on 900), burying the
        // one you were actually reading (a:1, the newest visit stamp).
        let raw = "9 500 10 a:1\tnvim\n0 500 900 b:2\tclaude\n4 500 900 c:3\tk9s\n";
        assert_eq!(
            strip_sort_keys(raw, Order::Visited),
            "a:1\tnvim\nc:3\tk9s\nb:2\tclaude"
        );
    }

    #[test]
    fn a_never_visited_window_falls_back_to_recency_rather_than_list_order() {
        // Nothing stamped yet — a fresh server, or any window the hook has not
        // seen — must read exactly as recency rather than as tmux's own order.
        let raw = "0 100 1 alpha\n0 300 1 gamma\n0 200 1 beta\n";
        assert_eq!(
            strip_sort_keys(raw, Order::Visited),
            strip_sort_keys(raw, Order::Recency)
        );
    }

    #[test]
    fn visited_is_the_order_until_another_is_chosen() {
        assert!(order_from(None) == Order::Visited);
        assert!(order_from(Some("bogus")) == Order::Visited);
        assert!(order_from(Some("recency\n")) == Order::Recency);
        assert!(order_from(Some("session")) == Order::Session);
    }

    #[test]
    fn the_three_order_labels_are_what_the_border_shows() {
        // These strings are both the picker's label and what order_mode reads
        // back off disk, so the pair has to agree.
        let labels: Vec<&str> = [Order::Recency, Order::Visited, Order::Session]
            .iter()
            .map(|o| order_label(*o))
            .collect();
        assert_eq!(labels, ["recency", "visited", "session"]);
    }
}
