# The Iced desktop

The `agentdocker-ui` entry point uses Iced. It reads the same local
daemon as the CLI. Packaging ships the CLI, daemon and desktop together.

## Project model

Projects combine two paths into one catalog:

- **Discovered projects** appear when the daemon observes registered or supported
  running agents and can identify their working directory.
- **Add project…** chooses an existing folder and pins its project. Adding does
  not launch anything, create repository files, or edit provider configuration.

Identity follows the existing host project discovery rules. A canonical physical
repository root joins pinned folders, discovered processes and registered
sessions. Registered project fingerprints supersede weaker discovery metadata.
Linked worktrees stay grouped under their repository; individual sessions retain
checkout and branch details. A launch uses the selected repository root, the
folder on the header title's tooltip. Other sessions have their own entry when a project cannot
be established. An installed desktop provider alone does not reveal its projects.

The app restores the last selected project and appearance on launch. Restoring
only changes the view; it does not restart sessions. Projects remain after their
agents finish. A missing folder keeps its saved entry and offers a recheck.
Unpin keeps a recent project; Forget removes the catalog entry without touching
files or sessions. Active discovery may subsequently restore a forgotten project.

`workspace.json` lives in the AgentDocker state directory. Its project catalog
is bounded to 512 entries and 2 MiB; it also keeps the column widths a person
dragged (`panes`). Atomic private-file replacement, one save in
flight and generation tracking prevent late writes from reverting newer choices.
Closing the window waits for the current preference changes. Corrupt or unsafe
preferences are preserved and reported instead of overwritten. Existing `ui.json`
appearance preferences are read when no new appearance has been saved.

## Words on screen

Every screen is cut to what a person acts on: a name, a state chip, a value
and the controls. Taglines, helper text, explanatory subtext and secondary
labels are cut, always. A screen or space that needs one of them to make sense
has a layout problem, and the layout is what changes — a clearer grouping,
order or control name — never an added line of explanation. Detail that is
only sometimes wanted lives behind the one door the screen already has
(Details, a chip's detail, a menu), not under every row. A state is a chip,
never a colour to be learnt or a word on the pointer alone.

## Navigation and visual decisions

Shared chat is the default project workspace.
Project switches preserve each conversation's draft and thread history without
marking hidden messages read. **Open project terminal** opens a fresh native shell
in the selected physical project folder, not the AgentDocker command console.
On macOS the directory is passed to Terminal as a file argument, never typed into
an existing prompt. Agent **Terminal** attaches an app-managed PTY for any runtime;
for external macOS sessions it brings the matching Terminal tab forward after
checking the provider's PID and birth time. It sends no keystrokes. Sessions in
other terminal applications show an actionable failure rather than opening a
second agent. Linux project-terminal launching is supported.
The chat composer stays in the viewport while long headers/forms scroll above it.
Compact threads have **Back to chat**; side panes collapse before the composer
loses its minimum width. Removing a project, including a vanished folder, selects
the replacement project's chat as well as its heading and preserves other drafts.
External Terminal focus allows 30 seconds for macOS Automation consent and explains
where to check the permission if the action times out.


| Destination | Everyday purpose |
| --- | --- |
| Projects | All projects home; selecting a project opens its shared Chat with a compact list of current agents. Agents is the second tab and Board the third; History, Files in use, Usage and AgentDocker commands are under More. Open project terminal is visible in the project header. |
| Inbox | Questions, retained answer drafts and messages addressed to the user; Messages (conversations, threads, read cursors) against a daemon that keeps them |
| Tools (rail id `connections`) | Installed tools and connection status. **Set up** appears for an installed tool missing MCP or hooks when no active session report exists. Expanded Details offers **Review setup**, health and history; setup plans use **Connect**, and applied plans offer **Undo**, as does a plan whose undo was interrupted |
| Settings | Appearance, terminal, update checks, installation, retained versions and font licences |

The line takes its visual language from a transit map. Use clear type,
strong rules and one line per item. A colour identifies a route, a word
names a state, and motion shows a change or continuing work.

- **Header.** A black strip 64 points high spans the window. The existing
  cube alone (`crates/ui/src/mark.png`, 36 points) sits beside Back and
  Forward. A project's Chat, Agents, Board and More tabs are 44 points high.
  The selected tab reverses the header colours. More names the active
  section and the Board count stays with its tab. The tabs scroll horizontally
  in a narrow window. The rail and workspace sit below the header.
  An empty place is the mark in a quiet tile
  at reduced opacity, or the one thing to do there, with no title or sentence
  (`view::empty`).
- **Every project has its own mark.** A rounded tile with the project's
  initial on a tint derived from the project's identity (`style::identity`:
  an FNV hash of the repository fingerprint, or of a root-path UUID without one,
  picks one of twelve hue stops; saturation and lightness are fixed per theme
  and a unit test keeps the ink at 4.5:1 on every stop). Colours stay the same
  across machines when they use the same repository fingerprint. Root-path UUID
  seeds can differ between machines or checkouts. Nothing needs to be chosen or
  stored. The tile leads each rail row at 20 points, the project heading
  at 32.
- **Agent identity.** In the session list and both project chat rosters,
  one component (`app/activity_meter.rs`) draws a 30-point ring with a
  four-point stroke, the name, and five bars four points wide with two-point
  gaps. The first role in display order supplies the letter. Without a role
  the ring is empty. The tool name stays visible beside the meter. The
  accessible action names the session and its standing. The session list uses the
  same nine tiles as the board. WAITING keeps the full standing
  *Waiting on a lease* on hover and in the accessible name.
- **Tool marks.** A session's details, a tool, a launch
  choice, a conversation with an agent, a transcript run, a board card's holder and a usage row by agent, model or provider show
  the vendor's logo on a quiet tile (`view::agent_mark`, `logo_tile`):
  Claude for Claude Code, Desktop and the browser extension; OpenAI for
  Codex and ChatGPT; Gemini, GitHub Copilot, Cursor, Windsurf, VS Code and
  OpenCode for theirs. A tool with no mark here (Aider, Goose, Amp), a
  person and an unknown runtime keep the identity monogram, and the
  notices AgentDocker sends carry the cube. The marks are the vendors'
  trademarks, shown only to say which tool a session is; they come from
  svgl.app's official logos, rasterised once to 96-pixel transparent PNGs
  (`crates/ui/src/logos/`, light and dark variants for one-colour marks)
  and decoded once each, like the cube — the build has no SVG renderer
  (`app/logos.rs`).
- **One standing per agent.** Every agent's signals fold into a few
  states with a fixed precedence.
  `agentdocker_core::standing::Standing::of` is the one function: **needs
  you** (an open question, a provider stopped at its own prompt, or held
  messages), **failed** (until seen), **working**, **parked** (waiting on a
  lease), **starting**, **finished since you looked**, **running**, **idle**,
  **ended**, loudest first, so sorting by it is the attention order.
  **Idle** is only an adapter's explicit report (`Activity::Idle`); a live
  session with no fresh report, or none ever (`Activity::Unknown`, no
  observation), is **running**, which claims neither work nor rest. Every
  view takes its words from `chip::standing`. Agents uses the flap and
  the inspector uses the chip. `Standing::label` is its
  word (*Needs you*, *Failed*, *Working*, *Waiting on a lease*, *Starting*,
  *Finished*, *Running*, *Idle*, *Ended*) and `Standing::word` its detail
  where it says more (which need, *finished since you looked*); attention for
  needs you, alert for failed, the accent for news, neutral for the rest,
  with an icon for each but running, idle and ended.
- **State, status and what it waits for.** The daemon's three-part answer
  (`agentdocker_core::status::IdentityStatus`, read from `activity`, never
  computed in the app) is drawn by `chip::identity` as up to three chips in
  one order — the state (`State::label`: *Working*, *Blocked*, *Done*,
  *Failed*, *Stopped*), the status this moment (`Status::label`: *Busy*,
  *Waiting*, *Idle*) and, only when something is waited for from the person,
  what for (`WaitingFor::label`: *Wants permission*, *Needs input*, *Sandbox
  request*, *Has a question*) — under the inspector's header
  (`inspector-state`, `inspector-status`, `inspector-waiting-for`). Idle and
  needs-input are therefore never one chip. Attention tone for a wait on the
  person, alert for failed, positive for done, neutral for the rest; the
  evidence (`Evidence`) is the status chip's detail, where a weak word says
  so. Nothing is drawn for a daemon that gave no answer. The standing chip
  stays the one-word summary on every row.
- **Whether an ended run comes back.** `chip::restart` draws the daemon's restart view (`RestartView::words`, from the last `restarts` answer of the current generation, joined to the record by its run; an `agent_restart_changed` only drops the agent's answer and asks again) beside an ended agent's standing chip, in the session row (`session-restart-<agent>`) and the inspector's header (`inspector-restart`): alert tone for a policy that gave up, neutral otherwise. Nothing is drawn for a live agent, for an answer read against another run of the record, or where the daemon could not say.
- **A launch at a dead end.** A managed container the daemon refused to go on
  launching (`AgentRecord::container_dead_end`) is drawn by `chip::dead_end`
  beside the standing word, in the session row (`session-dead-end-<agent>`)
  and the inspector's header (`inspector-dead-end`): `ContainerDeadEnd::words`
  as its words (*Start unknown: stop it before retrying*, *Preparation
  unfinished: stop it before retrying*, *Launch blocked: stop it before
  retrying*), `ContainerDeadEnd::why` its detail, alert tone. It does not
  replace the standing, which still says what the status and activity say
  (*Starting*), and it is gone once a stop is asked for or the engine reports
  the container running or exited.
- **Finished, not yet viewed.** When a session's activity goes from working
  or blocked to idle or finished while the user is not looking at its project
  in a focused window, the session is marked unviewed: its standing is
  *finished since you looked* (the **Finished** chip, the full words its
  detail and in the row's spoken label), its name is set semibold, its
  project's rail row takes the chip, and the Projects entry carries a total. Opening the project, selecting the
  session or going to its terminal clears it, as does the session starting to
  work again; waiting for the person (`Activity::Waiting`) is not finished and
  drops the mark. An idle report on its own never counts as viewing, and the
  observed state stays in the row's spoken name unchanged. Window-local state,
  never persisted (`shell::State::unviewed_done`, filled by
  `App::note_completions`).
- **Pull request chip.** An agent row whose branch has a pull request on
  GitHub carries one `Kind::Inline` button drawn as a chip
  (`App::pull_request_chip`, `view::pull_request_look`): the number and its
  checks in a word — *#&lt;n&gt; · Passed* positive, *Running* attention, *Failed*
  alert, *Merged* or *Open* neutral; its spoken name says it in full; it opens the page with `/usr/bin/open` or
  `xdg-open`, the URL one argument. `pull_request.rs` reads it with
  `gh pr list --repo <owner/name> --head=<branch> --state all --json …`, the
  repository taken from the git configuration's GitHub remote (upstream, then
  github, then origin), `gh` found on `PATH` or in the Homebrew directories,
  each call bounded at ten seconds. One round of at most eight branches runs
  off the UI thread and answers in one message, so a refresh costs one frame;
  a branch is asked again after two minutes, or fifteen seconds once the
  window regains focus. A failed lookup keeps the PR and marks its target
  unknown. A late answer from a lost round cannot replace a newer round.
  The **Held** suffix, tooltip, spoken name and Changes section explain a
  target hold separately from the PR's checks. Every open PR and worktree
  in a repository shares one target read per 120 seconds, including failures
  and focus refreshes. The chip matches the PR's base branch by name
  because its recorded base commit can be older than the live tip.
  If the default tip moves during the shared read, the chip shows **Held**.
  Nothing is persisted. With one scheduled workflow a normal read takes
  seven `gh api` calls — two live tip reads, one policy, one push page, one
  checks page and two event queries. Each extra schedule costs two calls.
  Each paged list stops at 20 pages. The whole target read has 40 seconds.
- **Colour roles** live in `app/style.rs`. The rail shares the ground.
  Ink fills a primary action, blue marks focus, and red is reserved for
  alarms and destructive actions. A card's line retains its colour while
  open. Done is grey. The line order is blue, green, purple, teal, magenta,
  orange. Pill and train text is white on light-theme lines except orange.
  Orange and every dark-theme line carry dark ink.

  | Role | Light | Dark |
  | --- | --- | --- |
  | Ground, ink | `0xF4F4F1`, `0x111111` | `0x16171A`, `0xF2F1EC` |
  | Rule, muted, hover | `0xC9C9C4`, `0x55554F`, `0xEAEAE5` | `0x3A3B40`, `0xA3A29B`, `0x202226` |
  | Header, label | `0x111111`, `0xFFFFFF` | `0x000000`, `0xF2F1EC` |
  | Lines | `0x0057B8`, `0x00783A`, `0x6F2C91`, `0x00727A`, `0xB5127A`, `0xE87200` | `0x4D9BFF`, `0x35C27A`, `0xB58CF0`, `0x2FC4CC`, `0xF06CB8`, `0xFF9A3D` |
  | Done, alarm | `0x55554F`, `0xD4002A` | `0x8C8B85`, `0xFF4B3E` |
  | Listening | `0x8A8A85` | `0x8A8A85` |

  Tests check label contrast on every line, surface and state chip in both
  appearances. The terminal keeps its independent ANSI palette.
- **One radius scale** (`RADIUS_XS` 4 checkboxes and an empty list's placeholder bars, `RADIUS_SM` 6
  controls, rows and tooltips, `RADIUS_MD` 8 menus, tracks and tiles,
  `RADIUS_LG` 10 cards) and one control height: a 13-point semibold label on an
  18-point line inside 7 points of padding is 32 points, for buttons, inputs
  and the split button alike. Depth is tint and hairline: ground, card and raised controls, with `overlay` (menus, popovers, tooltips, the
  launch dialog, the palette) the only surface above a card. Small menus and
  tooltips carry its small shadow; the dialog and the palette do not
  (`Colors::dialog_style`): they are large, and the scrim lifts them.
- **No blurred shadows on large surfaces.** tiny-skia renders a quad's shadow
  by building a per-pixel colour buffer for the whole shadow area on every
  frame, including the part scrolled out of view, which costs gigabytes of
  allocation with a hundred session rows. Cards and
  panels get depth from tint and hairline only. Tiny shadows on tooltips and
  the selected segment are a few hundred pixels and remain.
- **A state is a labelled chip: an icon and its word, with any fix beside
  it** (`app/chip.rs`). One component, `chip::Chip`: an optional 10-point
  icon and the state's word in 11-point semibold, on a wash of its tone, at a
  fixed 18-point height (`chip::HEIGHT`) that fits a row without making it
  taller; the row's name is clipped before the chip is. Five tones
  (`style::Tone`: neutral, positive, attention, alert, info) map onto the
  theme's muted, green, amber, red and accent; `Colors::chip` deepens the
  ink towards the text so the word holds 4.5:1 on its wash over every
  surface in both appearances (tested). The words come from each state's own
  word function — `Standing::label`, the readiness labels
  (`send_readiness::Readiness::chip`), `delivery::State::word`, lane and
  plan labels, the tool state — never a parallel vocabulary. The chip's
  accessible node is a label named by its words; a tooltip, when there is
  one, is detail only (a time, a reason, who) and is the node's value. Every
  state is one, healthy ones included; a fix (**Restart…**, **Set up**,
  **Resume delivery**, **Answer**, **Reconnect here**, **Connection**) is a
  button beside it. A failure is the alert mark (`view::alert_mark`), a chip
  in the attention tone with the head of its words (`chip::headline`) and all
  of them its detail, or, for an error that reads as a sentence,
  `view::error_line`: the amber mark with its first line clipped beside it,
  all of it the mark's accessible name; `view::dot`
  remains only beside words that already say it — a tag's or a role's colour
  beside its name, and the lead of a worded line (`view::status_word`,
  `view::notice_line`, `look::status_line`, the toast). A screen reader and the workflow driver
  hear what the eye reads.
- **Controls have kinds** (`controls::Kind`) on one ladder: one filled
  *primary* action per screen, *secondary* actions as hairline outlines with
  no fill, *ghost* words for tertiary actions (Cancel, Dismiss, Details,
  Pause…), *quiet* rows that only gain a surface when hovered or selected (and
  *inline* words with the same quiet look at their own width), underline
  *tabs*, *segments*, *nav* rows inked with the rail's roles, red
  *destructive* words for a menu's Remove or Forget, and a solid red *danger*
  fill for an armed stop. The primary fill is ink (`primary`, its label
  `on_primary`), and a selected control is a neutral wash with the full ink,
  never the accent. Hover and press are washes of the ink over whatever
  the control sits on, so one rule reads on the ground, a card and the rail.
  The keyboard focus ring is a 2-point accent edge drawn inside the control.
  Every kind is the same keyboard-focusable, AccessKit-labelled control; a
  custom-content button still carries a spoken label.
- **One five-state interaction table** (`control_state::look`, consumed by the
  Iced window through `controls.rs` and `controls/composer.rs`) defines the
  five looks (`Rest`, `Hover`, `Pressed`, `Focused`, `Disabled`) and
  platform-neutral cursor (`Default`, `Pointer`, `Text`) for all nine control
  families. No window screen invents its own look outside this table; exact
  mix ratios live in `control_state::look`.

  | Control family | Rest | Hover | Pressed | Keyboard focus | Disabled |
  | --- | --- | --- | --- | --- | --- |
  | Button (`Primary`, `Secondary`, `Ghost`, `Danger`, `Segment`, `Tab`) | Primary filled ink (`primary` / `on_primary`), Secondary hairline, Ghost muted, Danger red, Segment card thumb when selected, Tab header pair | Ink wash over surface (`primary_hover`, deepened Danger, or shifted Tab fill); pointing-hand cursor | Deeper ink wash or primary/danger step while mouse button is down | 2-point inset contrasting accent edge (never hover's wash) | Lowered ink and dropped wash, default cursor, no hover change |
  | Icon button (`Standard`, `Header`, `Rail`, `Primary`, `Stepper`) | Transparent (or `primary` for composer Send) with surface-matched ink | Surface ink wash and full ink; pointing-hand cursor | Deeper wash while held | 2-point inset accent edge (contrast-adjusted on the black header) | Lowered ink, no wash, default cursor |
  | Row (`Quiet`, `Nav`, `BoardCard`, `Choice`, `SearchTrigger`) | Ground or transparent (neutral `raised` wash when selected, never accent; `Choice` bordered) | Ink wash over surface; pointing-hand cursor | Deeper wash while held | 2-point inset accent edge | Lowered ink, default cursor, inert under pointer |
  | Avatar (clickable) | Card disc with neutral, role or amber ring | Ink-tinted disc fill and highlighted ring; pointing-hand cursor | Deeper fill and stronger ring while held | 2-point inset accent edge | Lowered ink and border, default cursor |
  | Action chip (`Toned`, `Swatch`) | Toned state wash with hairline (or swatch preview ringed in accent when selected) | Deepened wash and stronger hairline; pointing-hand cursor | Deepest wash and edge while held | 2-point inset accent edge (`Toned`); 2-point outset accent ring with a 2-point gap (`Swatch`, distinct from selection) | Lowered ink and wash, default cursor |
  | Link | Transparent with text ink | Ink wash and full ink; pointing-hand cursor | Deeper wash while held | 2-point inset accent edge | Lowered ink, default cursor |
  | Switch (`on` / `off`) | Accent track (`on`) or muted track (`off`) with contrasting thumb | `accent_hover` (`on`) or ink-shifted track (`off`); pointing-hand cursor | Deeper track press distinct from hover | 2-point outset full-strength accent ring with a 2-point gap (identical on and off) | Lowered track and thumb opacity, default cursor |
  | Menu item (ordinary, selected, `Destructive`) | Transparent, reversed ink when selected, red when destructive | Ink wash, red wash, or shifted selected fill; pointing-hand cursor | Deeper wash or selected press | 2-point inset accent edge | Lowered ink, default cursor |
  | Text field (`input`, `secret_input`, `composer`, `markdown_editor`, `bare_input`) | Card fill, `line_strong` 1-point hairline (or transparent when bare) | Stronger border or subtle bare wash; text cursor | Pressed fill and edge until focused | 2-point inset accent edge | Raised fill, quiet `line` border, muted value, default cursor |

  Controls never shift size by a pixel between states, introduce no new
  colours or large shadows, and hold WCAG contrast across light, dark and
  every accent exposed by `Colors::accents` (≥4.5:1 ink on active states
  `Rest`, `Hover`, `Pressed` and `Focused`, and ≥3:1 for the focus ring;
  `Disabled` controls use dimmed ink and are exempt from the 4.5:1 text
  requirement per WCAG). Reduced motion changes how a transition arrives,
  never whether a state shows. Actions that take time confirm themselves in
  the control itself (**Copied** with a generation-numbered 1.8 s one-shot
  timer and check mark, **Sending…** with a busy mark on composer Send,
  **Pausing…** while pausing). An automated gate walker discovers every
  control from `accessibility::Collect` across the window's screens and fails
  if any acting control lacks distinct Hover, Pressed or Focused visuals or
  the right cursor, or if any disabled control or standalone label reacts to
  the pointer; a source backstop prevents raw Iced buttons, inputs or editors
  outside `crates/ui/src/controls*`.
- **Menus float.** `controls::popover` lays out its anchor where it stands
  and, while the application says it is open, places its popup as an
  overlay under the anchor (above it when there is no room), aligned to the
  anchor's start or end and kept inside the window; a press outside both or
  Escape asks for it to close. Opening a menu moves nothing on the page, and
  a press anywhere on an open menu — its padding, a separator, a line of
  text — stays in it rather than reaching the control beneath. A menu opened
  from the keyboard takes the focus to its first entry (`shell::State::
  pressed` tells a pointer-opened menu, which leaves the focus alone; Enter
  or Space that a control takes says `Message::KeyPressedControl` before its
  action, so a menu reopened from the keyboard after a click is the
  keyboard's), since overlays come last in the Tab order, and remembers its
  opener (`shell::State::menu_opener`). The popup says how it closes, ahead
  of the menu's own message: `Message::MenuEscaped` gives the focus back to
  the opener; `Message::MenuChosen` (Enter or Space on its focused entry)
  does so once the choice has closed the menu, unless the choice opened the
  launch dialog or the palette (`shell::Layers`: a dialog the menu sits in,
  as Model and Effort sit in the launch dialog, was open before it and does
  not count); `Message::MenuPressedAway` and any pointer press forget the
  opener. The roles menu and the launch dialog's Model and Effort
  menus take the keyboard's focus the same way.
  Iced runs operations over overlays too, so the popup's controls are
  focusable, carry accessibility nodes and are found by the workflow driver.
  The project row's **⋯** menu (Rename…, Pin, Remove from list),
  the **More** tab's menu and the **Launch agent** split button's menu of
  installed tools all float this way. More aligns a bordered panel with a
  hard shadow to the right edge of its tab. It opens immediately. Plans,
  History, Files in use, Usage and AgentDocker commands precede a rule and
  Pin or Unpin project and Forget project. The current destination reverses
  the ink and exposes its selected state to AccessKit. Keyboard focus starts
  on History. Short windows reduce the row height to keep every entry in reach.
  A project row's **⋯** shows only under the pointer, on the selected row and
  while its menu is open; elsewhere it is drawn transparent but stays a
  control for the keyboard and assistive technology.
- **One menu.** Which menu is open is one value, `shell::State::menu`
  (`menu::Menu`: More, the launch tools, a project's, Open in…, an agent's
  roles, the launch dialog's Model or Effort, the board's tag filter, the open
  card's). Opening one (`App::open_menu`, `App::toggle_menu`) puts it in the
  place of whatever was open, so there is never a second, the board's two
  included, which are drawn in the page and float nowhere (`Menu::floats`
  tells them from the rest for the focus rules above). Everything that closes
  menus calls the one `App::close_menu`: going to another screen, another
  project, Back and Forward, selecting a session, a notification's route,
  opening the palette, opening or closing the launch dialog, and Escape. And
  so that no way to another screen is missed, the function every move passes
  through (`App::navigating`) closes the menu that was open when the move
  began if the move ends on another screen: a session's terminal opening and
  closing set the screen themselves, as does the terminal the window opens
  later for a launched or reconnected session. A menu the move opened where it
  arrived stays. What
  a menu held of its own goes with it (the name being typed in a project's
  menu; in an agent's roles, the palette being edited and the delete pressed
  once). An open card closes its own menu and no other. On the board, Escape
  still closes one thing per press, the open menu first.
- **Type.** Bundle Overpass 600 for text and 800 for headings and keys,
  Overpass Mono 500 and 700 for fixed-width text. The static faces and
  their checksums live in `crates/ui/src/fonts/`. The SIL Open Font License
  is readable in Settings under Fonts and ships in the package's licences.
- **Motion.** Only `Standing::Working` keeps an agent's meter moving. The ink ring
  pulses over 1.6 seconds and the bars bounce independently. A listening
  agent has a grey ring and flat grey bars. A still working agent keeps
  its ink ring and five unequal bars. The pulse and bars stop on focus loss,
  under the launch dialog or command palette, and with Reduce Motion.
  Hidden rows and still meters request no frames. Visible working meters
  share a clock and request redraws directly from the widget, without
  application messages. Cap continuous motion at five frames per second
  to leave time for input even on a full repaint. Only visible working
  indicators run continuously. A state flip or a train moving between
  stations plays once per change and rests. A clock never wakes an idle
  window. OVERDUE follows the first ordinary refresh after local midnight.
  The ignored `fifty_rows` test replays still, clock, flip, travel,
  arrival, moving dashes and working frames through the release renderer at both pixel
  densities, with both a retained buffer and a fresh one.
  The preference is read off the UI thread on startup and every ten
  seconds thereafter. Only a change reaches the window. macOS uses
  `NSWorkspace.accessibilityDisplayShouldReduceMotion`. Linux uses
  `[KDE] AnimationDurationFactor` in `kdeglobals` on KDE (zero disables
  motion) or `org.gnome.desktop.interface enable-animations` through
  `gsettings` elsewhere. The window stays still until the first reading.
  An absent preference permits motion.
- **Jump to… (⌘K, Ctrl+K elsewhere).** A search field at the top of the
  rail (`command-palette`) and the shortcut from anywhere, including a
  focused text field, open one palette (`app/palette.rs`): a search field
  (`palette-search`) over grouped rows, the groups parted by hairlines rather
  than headings — Agents (unsearched, only those whose
  standing calls for attention, loudest first; searched, every live one, its
  standing word in the description; the row's mark is its tool's logo and
  its standing chip follows the name; a row may carry a second action, run with ⌘Enter and
  marked with a terminal glyph while highlighted, which for an agent is its
  terminal), Go to
  (All projects, Messages or
  Inbox, Tools, Settings, with their ⌘2–⌘4 shortcuts), Projects (each with its
  mark), Actions (Launch agent… with a nested page of installed
  tools, Open project terminal, Pause…, Add project…, the other appearance)
  — each row an existing message (`palette-item-<kind>-<key>`). A row's
  description (an agent's standing word, a project's folder) is searched and
  spoken, and its shortcut and second action spoken, none of them drawn:
  there are no keycaps and no key footer, and a search that matches nothing
  shows the search glyph. Matching is
  case-insensitive, in tiers that never mix: label prefix, then every term
  starting a label word or the label's initials starting with the query, then
  a substring, then words of the description, then (three or more letters)
  the query's letters in order in the label. Up/Down or Tab move the
  highlight, Enter runs it, Escape clears the search, then leaves a nested
  page, then closes; Backspace on an empty search leaves a nested page. The
  keys are read by a wrapper at the window root because a focused field
  otherwise types the *k* and keeps Escape. The window is always the first
  layer of one stack, with the launch dialog and the palette as optional
  layers over it, so opening either resets nothing underneath but the open
  menu, which closes: a menu does not float over a layer nor wait open under
  one.
- **Back and Forward** (`app/navigation.rs`). Two arrow buttons beside the
  mark (`history-back`, `history-forward`, read as *Back* and *Forward*, the
  chevron glyphs) go through the window's places; each is disabled while
  there is nowhere to go, and its tooltip names the destination (*Back to*
  project *· Chat*, *Forward to Settings*). A place is the screen and what
  is open on it, only what that screen shows: the project of a project
  screen (or All projects, or Other sessions), the session on Agents, the
  attached session on Terminal, the board chosen and the card open on Board,
  the conversation and thread on Messages, the thread beside a project's
  Chat, the agent's thread in Inbox, and on Messages and Inbox whether the
  conversation or the list of them is on view (a compact window shows one
  at a time; **Conversations** going to the list is a move). Hover, menus, drafts, searches, filters, layout, scroll and a
  plan open on Plans are not places. Every update is one move: the place
  before and after an update the person makes — a click, a key, a link, a
  palette row, a notification, an assistive technology's action — are
  compared, and a different place keeps the earlier one behind and drops
  what was ahead; updates nested in it are part of it. The window's own
  updates (ticks, replies, saves, its window events) refine the place on
  view and record nothing, so a reply that closes a pruned thread or settles
  a conversation never drops what was ahead; the two that finish what the
  person asked — a launched or reconnected session's terminal opening, a
  notification's destination opening — are moves. A move also ends a
  notification being followed: it is one value (waiting for its data, or
  shown, with the search for its row and the scroll owed to it), and every
  move, a notification's own excepted, ends all of it when where the person
  is differs afterwards, so no control has to remember to. Where the
  person is, for this, is the place and the plan open or asked for on
  Plans: not a place, and still somewhere they chose to be. Going Back or Forward
  restores the place by the messages that went there (the project, then the
  screen, then the board before its card, the session, conversation or
  thread, then the list or the conversation) and keeps the place left on the
  other side, recording nothing. A terminal still attached keeps its
  connection and its pane is given the keyboard again, as attaching does;
  otherwise the session is attached anew. A place equal to the one on view,
  or whose project is no longer listed, whose session is no longer known
  (for Terminal, no longer attachable), whose board is no longer among the
  project's, or whose card was archived (an archive event takes its places
  away; a card missing from its board read in full is gone too) is passed
  over and let go. At most a hundred
  places are kept behind, the oldest going first; the history is
  window-local and never saved. ⌘[ and ⌘] (Control elsewhere; the bracket
  character, or the bracket keys' place on layouts that type another
  character there; no Shift or Option) and the Browser Back and Forward
  keys are read by the window-root key wrapper ahead of a focused field,
  which would otherwise type the bracket; a held key does not repeat them.
  On Linux and Windows the Terminal screen keeps Control+[ and Control+]
  (Escape and detach), as it keeps Control+K; the Browser keys go back and
  forward there too. Over the open palette they are
  swallowed, and while the palette or the launch form is open Back and
  Forward do nothing. The mouse's Back and Forward buttons go through the
  window's event subscription wherever the pointer is. Tests:
  `back_and_forward_walk_the_places_the_person_went`,
  `a_new_place_after_going_back_drops_what_was_ahead`,
  `history_keeps_the_newest_hundred_places`,
  `transient_state_and_the_same_place_are_not_recorded`,
  `back_restores_the_session_card_and_thread_that_were_open`,
  `back_restores_the_board_before_its_card`,
  `the_list_and_a_conversation_are_places_of_their_own`,
  `back_to_an_attached_terminal_gives_it_the_keyboard`,
  `back_passes_over_places_that_are_gone`,
  `the_windows_own_changes_refine_the_place_and_a_launch_moves`,
  `the_arrows_are_disabled_at_the_ends_and_name_where_they_go`,
  `keys_and_mouse_buttons_go_back_and_forward`.
- **Segmented controls** (`controls::segment` in a `segmented` track) pick one
  of a few peers: the session filters and the theme. The track is an inset
  with a hairline; the selected segment is a card-coloured thumb with a
  hairline (and, in light, a one-point shadow), the others muted words.
- **Marks explain themselves.** Where a mark that is not a state has no
  words beside it, pointing at it shows them: a rail project tile gives the
  folder, how many agents are live and how many finished unviewed (`hint`);
  an icon button says its name (`tip`). A state never relies on the pointer:
  its chip prints its word. The hover target is padded to about sixteen
  points; the mark itself stays small.
- **Tabs carry names.** The current section has a light background and
  dark text. The Board count uses a solid amber fill in both appearances.
- **An idle window costs nothing to speak of.** Every message Iced delivers
  ends in a whole frame: on macOS the software surface starts from a fresh
  buffer each time, so the window is painted entire and copied to the
  compositor. Frames are
  therefore rationed rather than made cheap. State arrives through the
  daemon's event stream and the workers' wake, never by polling for a
  redraw; the clock sweep that keeps "12s ago", a question's time left and
  the toast's eight seconds (`STATUS_FOR`) honest runs every two seconds while the window has focus
  and every thirty while it does not (`FOCUSED_SWEEP`, `UNFOCUSED_SWEEP`),
  since nobody reads those labels in a window they are not looking at; and a
  wake becomes one frame forty milliseconds later (`WAKE_SETTLE`), so the
  seven answers to a sweep's snapshot requests, which land within a few
  milliseconds of each other, are one frame rather than seven.
- **Board, History, Files in use, Usage.** The board map
  (`app/board/map.rs`) shares one horizontal scroll across the station
  headings, tracks and rows. Every lane in the Backlog, Ready, In
  progress, Review or Done category has a station in board order, even
  when several share a category. Its centre is half a station width
  after the previous boundary. Blocked and Cancelled use fixed-width
  drop targets beyond the track wherever those lanes sit in the board's
  order. Keep each lane's count, limit, filing control and terminal
  archive action.
  A card's stable colour is FNV-1a over its id bytes modulo the six
  routes. Its key and train use the same fill and contrasting ink.
  The 44-point track area (32 in Compact) carries a six-point empty line, an eight-point
  travelled line, 16-point rings and a 38 by 24 train. The holder's
  initial goes inside. A free train is empty. Give the signal and the
  first open prerequisite's key room clear of neighbouring stations.
  Use one height per density, including the signal and blocker key.
  Reserve the widest inline gap across the map. The title and full holder
  name are on the whole row's tooltip. Tags, dates and the pull request
  action belong in Table and the editor. STATE has nine split tiles and
  SINCE uses the time in the actual lane.
  On opening, the travelled line grows from the left. A train eases to
  its new station in either direction from its current position. A
  working holder moves dashes ahead of a held, working train. CHANGES
  flashes the train once and leaves it red. OVERDUE, CHANGES and BLOCKED
  use alarm lettering. A wait keeps its signal and key under an alarm.
  Changed words flip in pairs of tiles from left to right. Keep the last
  settled accessible name through an interrupted flip. Publish the final
  name once on the row itself, so only the focused row speaks. No live
  region. Redraws share the meter's deadline. Hidden rows, focus loss,
  the launch dialog, the palette and reduced motion settle immediately.
  Input stays on the row throughout.
  A held train keeps its station. WAITING has an amber light and ordinary
  ink. BLOCKED uses the alarm light and lettering. Done is grey. A
  cancelled route has a hollow key, struck title, dashed track and crossed
  terminus. Words and shapes carry every distinction without colour.
  Each row keeps one AccessKit action with its key, title, holder, lane
  and state. Release where pressed to open the editor immediately below.
  A lane heading or closed fold takes a drop at the end of that lane.
  Dropping on a row inserts before the card in its actual lane.
  The editor's moves are icon buttons named in their tooltips.
  **Save** is its one filled action.
- **History, Files in use, Usage and AgentDocker commands** share a single
  screen title and a three-point ink rule. History connects the centres of
  its journal rows with a six-point line. Named local day dividers separate
  days. Each row carries the local time (moment and age on hover), station,
  role ring, author, kind in capitals, optional passive card pill and journal
  details. The fields wrap together as space narrows. A single accessible
  label gives the facts in order with the kind in sentence case. A unique
  task resource, or in its absence a unique whole summary key matched as in
  Chat, must resolve in the selected project's loaded board. The station and
  pill use the map route for that id. Otherwise the station uses ink alone.
  The shared rows player draws the line down once on opening, bringing in
  stations as it passes. Labels are final from the first frame. There is no
  pulse, speech or replay on refresh. Reduced motion settles immediately.
  Files in use keeps the lease meters. Commands keeps the configured
  terminal colours and output size. Usage leads with range and grouping as
  segmented controls and the collection chip (its progress and the
  overhead its detail), then four totals, then one framed table with
  sentence-case headers and right-aligned numbers (a share bar from 1180
  points wide); nothing under the table and no legend, since a marked count
  says what its mark means on its tooltip and as its accessible value (a
  `Label` node named by the count, as a chip's detail is), and a total
  also what the totals do not cover.
- **Messages** (`app/messages.rs`, helpers in `app/messages/look.rs`). The
  conversation list is the project chats — each project's chat on its project
  monogram, named for the project, opening that project's Chat — then, under
  a rule and with no group label, the direct messages, rows of a 28-point mark,
  the name alone, cut with an ellipsis, a *Live* or *Ended* chip, and a quiet
  unread count (the `@n` count in the accent). Only conversations with something in them
  are listed, an ended session's only while it holds something unread, and
  nothing folds: what two agents said to each other is not listed. `#all`, channels, the
  daemon's contested-path rooms and its notices to an agent are not listed
  (`messages::hidden_kind`); their unread is read through as each list
  arrives (`App::read_hidden_conversations`, once per newest message), and
  the CLI reads them (`agentdocker history`, `agentdocker channels`). The
  history in Messages and threads groups messages into runs at render time — one mark and one header
  (the name, its time on the pointer, a *Question* or *Handoff* chip)
  until the sender or kind changes, five minutes
  pass or a message names the person — with flat rows in the full text
  colour; AgentDocker's notices are single muted lines on a small disc, led
  by its name. The
  day and the start of the unread part are bare rules named for a reader
  (`said`); unread rows are tinted under the accent **New** rule; the open thread's message
  and a notification's target carry a 2-point accent rail, a mention an
  amber one. The person's own message carries one delivery chip
  (`chip::delivery`): the loudest state's word — a problem before a wait, a
  wait before a delivery, a delivery before an answer — with how many
  recipients it is true of when there are several (*Delivered · 2*,
  *Waiting · 1 of 3*), every recipient's line its detail.
  **Reply** is drawn only under the pointer or keyboard focus
  (`controls::hover`: unlike Iced's own `hover`, only the keyboard's ringed
  focus keeps it showing, not a click's), so it is always present for the
  driver and assistive technology. `controls::framed_composer` is the field, a hairline
  and a footer holding only a 28-point send arrow (`send-<key>`,
  spoken *Send*), the whole frame showing focus; the keys are in the field's
  spoken name. Lines under it say the error, the queued state with
  **Details** and recoveries, and the recipient's readiness is its chip
  beside **Connection**. Mention offers float above it, the names alone with
  no heading. A field that cannot send names why in a word (*Session ended*,
  *Read only*). The thread is headed by
  the channel glyph, where it is on the pointer, and quotes
  its parent on the accent rail; the new-conversation form is a card listing
  the agents a direct message can go to. Loading is a *Loading…* chip. A question put to every agent
  shows its card in the direct conversation with whoever asked it. A
  conversation's header is its name, the topic on its tooltip, and a direct
  conversation's *Live* or *Ended* chip; a project's Chat has none. The
  project Chat log (`messages::log`) has an ink rule and one row per
  message, separated by hairlines. Keep local time, still role ring
  (solid Y for the person), name and text in columns. Fold the sender
  above the text on narrow screens. Match whole card keys before folding
  long text, using only this project's loaded cards. The board's key pill
  sits in the text, with one accessible label for the original words.
  Under the person's own message the chip keeps its words and detail.
  Beside it a decorative three-stop line shows the least advanced
  recipient. Only Delivered or Answered reaches the middle, only
  Answered the end. Paused and Not delivered have alarm words.
  Close the line without a train only when all deliveries have failed
  permanently. Reuse the map's seven-step travel for a visible forward
  change to the same message. First paint, backward changes, closure,
  reduced motion and a return to view settle immediately.
  **Agents here** beside the log and the narrow strip above it show the
  role ring, name, meter, tool, standing chip, the Agents signal, pull
  request and details chevron. The readiness words are on the signal's
  tooltip and in the row's accessible name. Keep **All agents** and,
  when agents ask, **Answer N**.
- **Tools, Settings, Installation** (`app/tools_view.rs`). Tools is one card of
  rows: a two-letter mark on the tool's tint, the name beside its state chip
  (the part of its words that is the state; the rest and the version its
  detail), then one action — **Set up** filled only for the first tool
  that needs it (an outline for the rest, and for all while a setup is under
  review) — and a
  **Details** disclosure with a definition list of the facts the tool has (MCP,
  Hooks, Shell, Version, Command, Browser, URL, Code), its live sessions as a
  name with its readiness chip and *MCP · recent* / *Hooks · none* contact
  chips, and no explanatory notes: where to paste the connector URL is its
  tooltip, and an incomplete inventory the alert mark. Busy is a *Checking…*
  chip and a failure one line beside the alert mark. The connection check is a *Configuration
  checked* chip or the alert mark per tool, the problems its detail. A setup review is one card named
  for its tool (or Shell): a block per file
  with a path header, +N and its MCP, Hooks or Shell lines tinted with a left
  bar, and a footer of the state's chip whose one filled action is
  **Connect**. Settings is a grouped form, as macOS
  forms are (`form_section`): each group's name, 13 pt extra bold, sits above a
  card of rows; a row is its 13 pt name on the left and the control on the
  right, padded 8 by 14, with rules inset 14 (the same rows serve
  Installation), and no row or group has a line of why: the theme as a
  segmented control, text sizes as `− 14 pt +` steppers, switches for
  notifications, roomier rows, the menu bar item (macOS only; a switch read
  aloud as what pressing it does, *Remove the menu bar item* or *Show the
  menu bar item*), update checks and preview builds, terminal
  colours as preview swatches with an accent ring. A dedicated
  **AgentDocker's dock** section on macOS carries its on/off switch, display
  picker, full-screen and resting switches, and the three auto-open switches
  (*Questions*, *Prompts in a terminal*, *Messages held*). Fonts opens the bundled
  licence in place.
- **AgentDocker's dock** (`agent_dock/model.rs`, `agent_dock/macos.rs`,
  `app/agent_dock.rs`). One pure, `PartialEq` `DockViewModel` derives avatars
  (using `agentdocker_core::model_maker` and `Logo`), standing badges with
  project-pause overlays, attention ordering with hover/open-card order lock,
  top-edge card pointer geometry, and the accessibility tree with no timestamps
  or ticking strings. When the derived view model equals the previous frame's,
  no native redraw is scheduled. On macOS, a main-thread-only (`MainThreadMarker`)
  non-activating transparent `NSPanel` draws directly from `DockViewModel` at
  `NSStatusWindowLevel`, centres below `NSScreen::safeAreaInsets()` on notched
  displays, traces each card and its top-edge pointer as one closed path so the
  hairline and WindowServer shadow follow both, exposes native
  `NSAccessibility` toolbar/button/list/group elements with one-shot
  announcements, and routes every interaction back through `App::update` on the
  main thread without touching files outside `AGENTDOCKER_HOME` or opening any
  network listener. The terminal
  pane has a header (agent over its folder in mono, a *Live*, *Scrolled back*
  or *Ended* chip and a small Detach) above the grid on its palette's ground,
  and no key footer;
  Commands is a panel with no heading (the More tab names it), an amber `$`
  prompt, a **Command** field, *Running* beside **Run command** while one
  runs, and nothing under it until a command has output. Installation leads with one update row: the
  state's icon on a disc, the version, the state's chip (*Update available*,
  *You have the newest release*, *No update published yet*; what to do its
  detail), then **Later**
  as a ghost and the update the one filled action (`UpdateLater` steps it down
  for that version, window-local); a schema change is the alert mark, busy a
  *Checking…* chip and a failure one line. Then versions in mono with status words, the
  Package and Prefix fields, and a stage rail for a plan under review.
- **Questions and approvals** (`app/view/approvals.rs`). A question card is
  headed by an amber tile, the question as its title (an MCP request leads
  with its server instead), and the time left as a chip (*4m left*, red in
  the last fifth, *Expired*); an answer on its way is a *Sending* chip, and a
  refusal one line beside the alert mark. Structured choices are full-width
  option rows in one card, the label on the left and its consequence on the
  right (the consequence is also the option's accessible value), a refusal
  (Deny, Cancel, Stop) in red; once one is chosen the others go and the
  chosen row stays filled, with a tick, while the answer is delivered
  (`shell::State::chosen_answers`, display only). A request to run, change
  files or reach the network is one framed card: a strip of the request's
  glyph (what it wants, on the pointer), who asks and the time-left chip, the
  command in a darker mono well behind an
  amber `$` with a copy button, the folder and the reason as lines led by
  faint glyphs named on the pointer, the deny note's *Why not?* line, and a
  footer that steps down — solid Allow, outline Review changes (file
  requests), plain-word Deny. Consent and form-safety wording are Accept's
  and Submit's tooltips, a required form field an asterisk with what it takes
  on the pointer, and an encoded domain the alert mark. **Needs you** is one
  card headed by its chip (*Needs you · n*; with nothing waiting it offers
  Connect and Set up, a tool and its control to a row, with no heading), its rows the asker (with a *Session ended*
  chip once its session has ended, or the errand's chip — *Wants
  permission*, *Has a question*, *Waiting for you* — for a wait at its own
  terminal), the ask on one line, the time-left chip and **Answer** as an
  outline, with **Show N more** as a ghost.
- **Meters.** A lease row carries a thin bar of the time left on it, the time
  on its tooltip; it turns amber under one fifth. A question's time left to
  answer is a chip in words, not a meter, red under one fifth. Rows do not say when a session
  started.
- **Rail glyphs are drawn, not shipped.** `app/icons.rs` strokes five icons
  (folder, envelope, joined nodes, sliders, plus) on a sixteen-point grid
  through the canvas widget, inked in the row's own colour, so they stay crisp
  at any density and in both appearances with no icon font or bitmap. The
  build enables `canvas` for this (tiny-skia geometry; no GPU renderer).
- **Scroll anchors.** Question cards and transcript lines carry container ids
  `notification-question-<id>` and `notification-message-<id>`; `controls::reveal(id)` scrolls one into view
  without moving keyboard focus, for notification routing and **Answer**. The
  message histories are anchored to their end (their scrollables' ids start
  `history-`): Iced reports their position from the top but takes a scroll
  offset from the end, so reveal converts it.
  Direct questions retained in Inbox after leaving the pending list use a
  160-character first-line preview and explicit Show/Hide question controls.
  Their full text remains intact. Notification routing expands its target before
  revealing it; details and navigation never submit or rewrite another draft.
  On the Messages screen the sidebar rows are `thread-<agent>` for a direct
  conversation (the inbox's id, so the same smoke drives both) and
  `conversation-<id>` otherwise; the composer is `reply-<agent>` or
  `compose-<conversation>`, a thread's `reply-thread-<message>` (its draft is
  keyed `<conversation>#<message>`, apart from the conversation's), thread
  links `thread-<message>`, the back controls `thread-back` (to the list) and
  `close-thread` (the thread's one close, a header action when wide and the
  way back when narrow, never both), earlier pages `earlier-<conversation>`;
  starting a direct message `new-conversation` (the + beside the search) and
  `new-direct-<agent>`; a mention offer `mention-<agent>`. On the Board
  Usage under More (`project-tab-Usage`): `usage-since-24h|7d|30d`,
  `usage-by-Agent|Model|Provider|Hour`; a marked count or total
  `usage-count-<row>-<counter>` / `usage-total-<counter>`, and an
  estimate `usage-count-<row>-estimate`. On the Board
  tab (`project-tab-Board`): a lane's `lane-add-card-<lane>` opens its
  `quick-add-<lane>` (activating it files), `lane-archive-<lane>`, a card
  `task-<id>` (opens it), its moves `task-back-<id>`/`task-next-<id>`,
  `task-approve-<id>`/`task-bounce-<id>` in a Review lane that is the
  person's, `task-hand-<id>-<agent>`, `task-release-<id>`,
  `task-archive-<id>`, `task-close-<id>`; `board-<slug>` switches boards;
  `board-more` for the next page; `board-filter-agent`, `board-filter-mine`,
  `board-tags` and `board-tag-<tag>`, `board-layout`, `board-density`; a
  table row `task-row-<id>`; on an open card `card-plan`, `card-attach`,
  `card-upload`, `card-link`, `card-start`, their choices `card-plan-<id>`,
  `card-attach-<id>`, `card-start-<runtime>`, `card-link-kind-<kind>`,
  `card-link-target`, `card-link-add`, and per file or link
  `card-file-<id>`, `card-file-unlink-<id>`, `card-link-open-<n>`,
  `card-link-copy-<n>`, `card-link-remove-<n>`; in the board's settings
  `tag-new`, `tag-color-<tag>`, `tag-delete-<tag>`, `rule-enter`,
  `rule-idle`, `rule-lane-<lane>`, `rule-days`, `rule-comment|move|archive|
  start`, `rule-text`, `rule-to-<lane>`, `rule-runtime-<runtime>`,
  `rule-name`, `rule-add`, `rule-on-<id>`, `rule-delete-<id>`. To-do
  (`todo`): `todo-<id>` opens a card, `todo-done-<id>` ticks it. Plans
  (`project-tab-Plans`): `plan-new`, `plan-<id>`, `plan-title`,
  `plan-status-set-<status>`, `plan-save`, `plan-card-<id>`, `file-add`,
  `file-<id>`, `file-delete-<id>`. The plan's Markdown is an Iced
  `text_editor`, not a composer: Enter is a new line there. The map's `lane-fold-<lane>` opens and closes
  that terminal lane. The headings and tracks stay aligned when the
  window narrows. The open detail fits the workspace. A composer's
  accessibility node carries its send as the input's action, which is what
  Enter does, so the smoke drives Enter as a click on the input's id. The screen takes an explicit height from the window (the
  window less the chrome, at least 320) because it sits inside the workspace's
  own scroll, where `Fill` has nothing to fill; `scripts/iced_workflow_smoke.py`
  asserts that reading a conversation acknowledges its rows and clears its
  unread count.
- **Layout.** A neutral rail (236 points to begin with, 204 when narrow) whose
  selected entry is a wash of the ink; a project row shows its loudest agent's
  standing chip (*Needs you · n* when several need the person), and a
  semibold name when something there is new; the Messages entry says
  *Unread* in a chip when only project chat is unread, and the Temporary fold
  counts its live sessions (*2 live*); the rail has no Projects label. Only a project has a page header;
  elsewhere the selected rail row names the screen. It is one toolbar
  line: the project's mark, its name (its folder on the name's tooltip), then three icon
  buttons named in tooltips (**Pause…**, the project terminal, **Open in…**)
  and the one labelled and filled action, the **Launch agent…** split button whose chevron lists the installed tools
  (`launch-menu`, `launch-with-<tool>`, each tool's command path on its
  tooltip). The section tabs sit in the window header above this toolbar.
  Typing a pause reason is its own tinted row under the header; while paused
  the header shows a chip that starts the reason (*Paused · reason*, the whole
  reason its detail when cut) beside **Resume**. **Launch
  agent…** opens a dialog over a flat scrim (no blur), with no title, that starts from the
  prompt: a composer (*What
  should it work on?*, sent as the new agent's first message once it is
  launched, optional), the installed tools as chips under it (a chosen one a
  neutral chip with an ink edge), the idle
  delivery switch for Claude and Codex and **Own worktree** on one row, each
  saying what it means on its tooltip, then **More
  options** for the name and the arguments, each field named by its
  placeholder, and Cancel and Launch at the foot. Pressing the scrim closes it. The rail and the workspace, and on the
  Messages screen the sidebar, the conversation and the thread, are
  `pane_grid` panes with a draggable divider between each (`app/panes.rs`):
  the widths are kept in logical pixels, not shares, so a window resize
  restores preferred widths whenever they fit. Preferred widths are bounded
  (rail 180–440, sidebar 200–560, thread 240–640) and rounded to whole pixels;
  a changed drag saves them in `workspace.json` (`panes`). Rendered side columns
  shrink to reserve at least 320 logical pixels for the conversation. If even
  the minimum columns cannot fit, Messages uses its existing one-pane
  conversation/thread navigation. Window resizing and text zoom recompute this
  layout without overwriting saved preferences. History only marks a conversation read
  when that same effective layout actually shows it; an open compact thread
  cannot acknowledge the hidden conversation. The two
  grids number their splits separately, so a resize event carries which grid
  it came from. The thread column is split off and closed with the thread.
  The dividers are 8 points wide, drawn as a 2-point accent line while
  hovered or dragged; at rest a hairline parts the rail from the page. Scrollbars are quiet: no
  track, a thin scroller in a wash of the ink. A narrow window keeps the
  fixed rail and the one column on view. Lists are rows inside a panel; prose sits in cards; the terminal
  and command output sit in a bezel of the chosen terminal palette's ground.
  Filters sit left and search right on one row. The background service is
  said once, at the rail's foot (`service_chip`), as a chip (*Connecting…*,
  *Reconnecting…*, *Service is older*) with the full words its detail, and only when it calls for
  something: connecting, since the window opened (`service-connecting`), reconnecting, after a service
  was lost (`service-reconnecting`), older than the app with **Restart…**
  (`daemon-restart`), or an update to install (`open-available-update`); a healthy one says nothing, and a lost
  connection has no second banner on the page. The bottom
  strip exists only while a restart is confirmed or under way. What just
  happened is a toast at the window's foot for eight seconds (`STATUS_FOR`),
  and a success the screen already shows (an answer, a launch, a rename, a
  saved setup) raises none; a page error is one clipped line beside the
  alert mark, with **Dismiss**. The page's alerts are kept by what raised them
  (`alerts::Alerts`, one line per `alerts::Source`: the workspace, the hooks'
  exclusions, a draft, a folder, a launch, a reconnect, a terminal, an
  editor), drawn each as its own line (`page-error-<source>`,
  `dismiss-error-<source>`) in that order. A source's line is replaced only by
  that source and cleared only by its own operation going through or beginning
  again, or by its Dismiss; no operation clears another's.
  Agents uses ruled rows (`view/agents.rs`). At 980 points of list width
  after the rail, scale and any inspector, the columns are AGENT, ROLE,
  TOOL, MODEL, CARD, STATE and MESSAGES. Below that, identity stays together
  above the card, state and signal. Below 580 points these wrap again.
  One session action owns the whole name, activity, tool, branch, reported
  model, usage, roles, held keys, standing and signal words. The name's
  tooltip carries the same facts. A held key uses the map's pill and route
  over the stable card id, with no separate focus stop. The list rechecks
  expiry on draw. The existing activity queue coalesces card and lease
  changes across projects.
  The nine tiles use the board's player. Its settled label includes the
  signal words. No live region announces a lens or card change. The three
  static 12-point lenses sit in ink, red, amber and green from left to
  right. The [desktop guide](DESKTOP-UX.md) lists the words for each.
  The action beside them opens review, copies the command, starts a live
  session or reconnects here when offered. The inspector keeps the guidance.
  The chat's agent list keeps activity and duration on the name's tooltip. An empty list shows three faint static rows in
  the shape of what will fill it; an empty project adds its next step, **Launch agent…**
  (`empty-launch`), and no words; a search that finds nothing
  offers **Clear search** (`session-search-clear`) alone. A
  session's panel has one filled action — **Answer** when it asks something,
  otherwise its terminal — Details as a definition list, and Stop at the
  foot: the first press turns that slot solid red, **Confirm stop**, with a
  square **Keep running** (`stop-session-cancel`) beside it.
- **Say each fact once.** Counts live in the sidebar (agents that need you
  per project, open questions on Inbox) and in the filter chips; the header does not repeat
  them. Messages in Inbox are transcript lines (when · who · what)
  rather than a card per message. As a rule, text on a screen is the
  labels of controls and the person's data (names, message bodies, card
  titles, paths), with one- or two-word placeholders: subtitles, explanatory
  paragraphs, empty-state sentences, key-hint footers and ids under headings
  are left out, and words that carry information move to a tooltip or a
  mark's accessible name.

Blue marks what is new, active and focused; selection is a neutral wash and
the primary action ink. Status always has words, as the tooltip and
accessible name of its mark where the screen shows only the mark. Session
actions sit beside a wide list and replace a narrow one, with an explicit
return button. Long content scrolls; focused controls are revealed.
The socket path is not shown; installation internals live in the plan a preview shows.
Shared Chat is the project default. The Agents tab defaults to current sessions;
finished runs sit in the collapsed Earlier
group under them (`sessions-earlier`) and unanswered questions have a
project-scoped Needs input filter. Current rows prioritize
questions, then newest sessions, with ID as a stable tie-breaker. Search includes
name, runtime, branch and session ID. Filter counts reflect that search.
Board, History, Files in use, AgentDocker commands and project management
live under More. The project terminal remains visible in the header. Tools shows
installed tools first and expands technical details on request. Full daemon
records remain intact: these are view filters, not registry deletion or migration.
Discovery suppresses known Codex Node launchers with a native child; the UI also
suppresses overlapping discovery/registration snapshots with matching known
PID and birth time. Live records the daemon holds for one provider session
(same known PID and birth time, runtime, project and `session_id`) are one row
and one count, under the record that stays (`identity::keeper`: input
delivered through it, then the first registered) until the daemon's sweep folds
the other into it. A browser agent from the connector counts as live only
within an hour of its last tool call (`AgentRecord::is_present`); past that it
sits under **Earlier**, *not connected* in its spoken name, still registered. Unknown identities
and distinct registered sessions remain separate. Legacy duplicate registry reconciliation is the offline `identity-repair`
command.

## Interaction contracts

- Observed process, installed tool, configured integration and current activity
  are separate facts. The app displays daemon observations and keeps unknown
  states explicit. Disconnection retains the last snapshot, said once by the
  rail foot's *Reconnecting…*; the session panel's readiness dot says
  *Readiness unavailable*.
- Something read from the service is a `remote::Remote` (or `remote::About`
  for a read about one card or session at a time), not an `Option`: never
  asked, being read, read, and failed with the value as last read are four
  cases, and a view draws each (`Remote::seen`). Every ask has a number
  (`remote::Ask`) that goes out in the command and comes back in the answer;
  only the answer to the ask that is out is taken, so a late answer cannot put
  back an older value or land on the card or session that was open before. A
  read the queue folds into one already waiting is answered by that one, whose
  ask the queue hands back (`queue::Sent::Merged`). A command the queue
  refuses is a failed read, said in the read's own place. When the link goes
  every read gives up (`Remote::give_up`): the ask that is out is no longer
  awaited, so its late answer is not taken, and a failure on the page goes,
  since a lost connection has no second banner; the value as last read stays,
  and `Msg::Connected` asks again for what is on view. The board's further
  pages, which answer by their request number and not through the read, are
  retired in the same place: a page that answers after the link went is not
  added, and **Show more** does not wait for it. A session's changes
  are one read about the selected session, and only that session's are asked
  for. The board's further pages are added to what was read and keep their
  own request numbers beside the read; usage shares one read between identical
  refreshes that are out together. Each case
  has a node the workflow driver can wait on: *Reading…* is `board-reading`,
  `todo-reading`, `card-reading`, `changes-reading`, `session-log-reading`
  and `usage-reading`; a failure is `board-error-mark`, `todo-error-mark`,
  `card-error-mark`, `changes-error-mark`, `session-log-error-mark` and
  `usage-error-mark`; a read that came back empty is `todo-empty` and
  `session-log-empty` (named for a reader, with no sentence drawn), and for a
  session's changes the words *Up to date*.
- A session comes on view through one function, `App::select_session`:
  chosen in the list, opened from elsewhere, Back and Forward, a launch, a
  reconnect, a notification's route. It marks the session seen, asks for its
  changes, and closes the panels, which are the window's and not the
  session's (`session_details`, `review_delivery`, `session_message`,
  `diff_file`) with the open menu. The one change of selection that does not
  go through it is the list giving the selected session another id: the same
  session, which keeps what was open.
- The link to the background service is one value (`link::Link`): connecting,
  until a service first answers; up; or down, keeping what the last service
  said. What a service says of itself (its version and place, whether it
  keeps conversations, the open restart question) belongs to its connection.
  A new connection asks all of it again and shows the last answer until the
  new one arrives, so nothing on view jumps. The event stream and the worker
  report on the service each in its own time, so the link counts its
  connections (`link::Connection`, one more each time it comes up or goes
  down), the worker reads the count as it starts a call, and what the call
  brings back carries it: the answer, and the call's own word that the link is
  up or down. The link takes only what was asked on the connection it has
  now, so what a replaced service answers late is never recorded as its
  successor's, and a call to it that returns late neither brings the link up
  nor takes it down. The event stream's own reports are always taken.
- Questions preserve drafts across navigation and failed sends. Duplicate sends
  are disabled while waiting. A successful reply means delivery, not proof that
  an agent consumed it or resumed work.
- Conversation/thread, session, question-answer and Board-card text persists under the desktop's
  state-root/daemon-socket identity. Only text is restored, never send state or
  queued receipts. Serialized atomic saves preserve the newest generation;
  close waits for it or reports failure with retry/explicit unsaved-close controls.
  Saves debounce for 250 ms with a one-second maximum typing delay. Admission
  keeps at most 128 drafts per kind, 16,000 characters per draft and 4 MiB of
  aggregate UTF-8 text; only empty drafts can be pruned. Files are private,
  versioned and bounded to 32 MiB; invalid loads disable writes and preserve the
  file. Explicit structured choices use the answer queue directly even when draft
  storage is full; failed delivery preserves earlier typed text. They still require
  a current question and any applicable file review. Answer drafts retain their original question IDs; confirmed completion
  removes them, while failed delivery keeps them. No approval, review or send
  state is restored. Version 3 reads version-1 message and version-2 answer files
  without rewriting them until the next edit. Board titles and acceptance text
  remain keyed to the original project, with 200/4,000-character limits and the
  same aggregate storage budget. A confirmed filing clears only that project's
  draft; a refused or old response cannot clear newer text. No filing state is
  restored and reopening never creates a card. Other forms remain window-local.
  A file's channel drafts (the `channels` field, kept so older files load) and
  conversation drafts for `#all` or a channel are let go on loading; nothing
  in the app can send them.
- Each conversation keeps its own draft and pending send. A late
  acknowledgement clears only the text it sent. Reading never drains the
  queue. Inbox messages follow their envelope destination and duplicate IDs
  appear once; payload fields cannot move them to another room.
- Launch uses an installed supported CLI, explicit arguments, the selected folder
  and a managed PTY. It does not restart on window launch. Stop requires a second
  explicit activation within five seconds; detaching leaves the agent running.
- Terminal transport retains bounded input/output, resize coalescing, scrollback,
  replay and shutdown behavior. Read deadlines bound a stalled reader's closure
  check; partial frames retain their bytes across deadlines, including splits
  inside UTF-8 characters. Closure is also checked between chunks so continuous
  unterminated output cannot hide it. Frames remain limited to 256 KiB and only
  complete JSON is decoded. The first input/output failure remains visible.
  The Iced widget draws the real VT grid, including
  ANSI/true colors, styles, wide Unicode cells and a cursor. Input supports native
  IME, Unicode, clipboard paste and application cursor mode. Drag to select a
  cell range, then use Command+C or Control+Shift+C to copy it. Selection holds
  only the visible grid while the parser continues draining output, so copied
  text stays tied to the highlight. Copy, Escape, typing, scrolling, resizing or
  leaving the window returns to current output. Wide and combining characters
  remain whole, and soft-wrapped lines join without extra newlines. With no
  selection, copy retains the existing visible-screen behavior.
- Commands run the actual bundled CLI in the selected project, without a shell.
  Output, history, request queues and execution deadlines remain bounded. Late
  results do not steal navigation focus.
- The app's requests to the daemon go through one bounded queue, which refuses
  a request when it is full or its worker has stopped. A refused request never
  reaches the daemon and nothing will answer it, so whatever was waiting for
  its answer is told at once: what a person started (a merge, a worktree's
  removal, a launch or a reconnect, a rename, a save, a send, opening a plan)
  gets its control back and says why, in the status line or where its answer
  would have been shown, and can be sent again. So does a read a person asks
  for by going somewhere: a session's changes, a thread being opened (its pane
  closes), the messages before the oldest shown, and the To-do page and a
  project's plans, files and memory while nothing of them is on view. A read
  the app repeats by itself is dropped without a word: the lists, the inbox
  and deliveries on its timer, a conversation's newest page with them, the
  same reads as above once something of them is on view, and a project's
  journal, which is marked as owed and asked again on the next tick without
  the project on view being taken for another. Every request
  names what its refusal gives back: the handler has no catch-all, so a request
  added later does not compile until it does.
- Setup and installation preserve their existing exact-preview/apply and
  undo/rollback checks. A framework migration does not relax process identity,
  release lifetime pins, queue limits or private state requirements.

Send receipts carry bounded recipient-readiness metadata into the draft for the
original session, conversation or thread. The default presentation is
one status line under the composer with a quiet **Details** link (spoken
*Delivery details*); expanded details scroll within a
180-point area and show named recipients plus explicit open/copy controls. The
snapshot is not persisted and never changes message acknowledgement, provider
consent or queue order. Expanded session/tool details, the readiness dots and
the Tools overview render the one readiness decision
(`agentdocker_core::readiness::decide`): its words, a tone by its state, and
one action for its one fix.

## Keyboard and native accessibility



All action buttons participate in Tab/Shift-Tab traversal and activate with
Enter/Space. Repeated key events do not repeat an activation. Escape closes
forms/details; Command/Ctrl+1–4 switch primary sections, Command/Ctrl+K opens
Jump to…, and Command/Ctrl+[ and Command/Ctrl+] go back and forward. F6 leaves terminal input;
Control+] detaches. Button focus follows stable identity when session rows move.
The focus ring follows the input modality, and one control has the focus at
a time:

- A press publishes `Message::Pressed(id)`, whose operation
  (`controls::focus_by_pointer`) runs after the view is rebuilt and marks the
  focus as the pointer's on whatever widget state the control has by then — a
  click that opens a session or lands while a new session reorders the list
  moves the control, and moved, it starts from fresh state. A control's fresh
  state carries its id, so a focus given to it survives the next rebuild. The
  operation leaves a target that already has the focus as it is (a field
  keeps the caret and selection the click made) and does not scroll it.
  `Message::Focus(id)` is the keyboard's, assistive technology's and the
  app's own: it shows the ring and scrolls the control into view.
- Only Tab, F6, an arrow, Enter or Space (no Command, Control or Option)
  brings the ring back to a clicked control. Tab and F6 step with
  `controls::step_focus`, which unfocuses everything but its target.
- A left press outside a focused control blurs it, sends `Message::Blurred`
  and redraws; the terminal does the same. A label (`Role::Label`: chips,
  statuses, read sentences) never claims a press. A control that becomes
  unavailable drops its focus. Enter or Space already captured by a widget
  before a focused button does not press it.
- The launch dialog focuses its task field (`shell::LAUNCH_PROMPT`) as it
  opens.

`app/interaction.rs` drives the whole window as Iced's event loop does
(`view::testing::Window`: events, the messages they publish, the rebuild, then
the operations), with taps whose press and release arrive together and clicks
a frame apart: a session row that moves, a row pushed down by a new session,
a half-hidden row, a field's caret, menus opened and closed each way (a
click, Escape, then Enter included, with no other key between), the roles
menu, the Model and Effort menus inside the launch dialog, a choice that
opens the dialog, and Back and Forward. Fixture projects sit at absolute
roots on every platform. Widget tests
in `controls` cover the keys, fresh state, the pointer and Tab operations, a
disabled control, a captured key and a label in a row.
Text inputs use Iced's native input-method support. Message and answer composers
use Iced's multiline editor: plain Enter sends through the existing button action,
Shift+Enter inserts a line, and clipboard paste retains line breaks. Native
selection/copy/navigation bindings remain intact. Preedit and repeated Enter
events never submit. The editor grows to 120 points and scrolls inside that
bound; receipt/error feedback retains its separate bounded scroll area.
Application drafts remain authoritative and limited to 16,000 characters;
cursor/selection/preedit are widget-local and never restored as a submission.
Changing destination resets focus. A send receipt, mention or notification edit
refreshes the editor from the same draft used by the accessibility SetValue path.
Native widget-event regressions cover these boundaries, including Unicode IME
commit and multiline paste; they do not replace physical keyboard/IME validation.
Unchanged view layouts retain the editor's shaped text so native captures keep
their drawn glyphs. Edits, navigation, font changes and resized bounds reshape it;
a renderer regression checks glyph availability across repeated layout passes.

The rendered controls supply AccessKit labels, roles, values, actions, focus and
physical-pixel bounds. The native adapter is installed before showing the window.
macOS uses NSAccessibility, Linux AT-SPI, and Windows UI Automation. Keyboard
widget tests and native capture automation complement these adapters; they do
not substitute for a human VoiceOver/Orca/Narrator and input-method trial.

## Build and validation

[Iced 0.14](https://docs.rs/iced/0.14.0/iced/) supplies the
[state/message/update/view model](https://book.iced.rs/architecture.html),
`Task` effects and `Subscription` observations. `app/shell.rs` owns transitions,
`app/view.rs` renders daemon state, and the existing bounded workers own blocking
I/O. The build enables `tiny-skia`, `crisp`, Tokio, X11/Wayland, advanced widgets,
canvas geometry for the drawn rail glyphs, and raster images without codecs. It excludes the default GPU renderer and image
codecs. The `png` crate decodes the window icon and the embedded mark. CLI-only
installs do not pull the GUI dependencies.

Use one cache for a build campaign:

```sh
export CARGO_TARGET_DIR="$PWD/target/iced"
python3 scripts/build_storage.py
bash scripts/verify.sh check
python3 scripts/build_native.py
python3 scripts/iced_workflow_smoke.py \
  --binary-dir "$CARGO_TARGET_DIR/release" \
  --output artifacts/iced-workflows
```

The workflow driver opens actual native windows in private disposable state.
A smoke window is kept beneath every ordinary window (`Level::AlwaysOnBottom`
whenever `--smoke-test` is given): it holds fixture data, so it must never land
on top of the installed app and be taken for it; captures come from the
renderer, not the screen, so they are unaffected.
A capture step waits one extra beat after the step before it: a screenshot
renders the last drawn frame, and text whose widget state changed since that
frame is skipped, so a capture taken in the same beat as a change can show a
stale layout with missing text. Captures from debug builds are slower to
settle than release builds and are for review, not for the acceptance report.
It drives the rendered controls' callbacks through question delivery, draft
navigation, terminal attachment, the Messages rail (no channel, `#all` or
contested room listed, a channel's messages read through), setup preview/apply/undo,
folder pinning, agent launch/stop, CLI commands, focus reveal, resizing, appearance
and a second launch. The Stop sequence waits for its control to disappear after confirmation, then
checks that the exact launched record exited; two clicks alone are not success.
Daemon and on-disk assertions verify outcomes. macOS also
probes the app's native NSAccessibility hierarchy. The driver does not claim
physical keyboard injection, provider consumption or a screen-reader trial.

Readiness trials explicitly enter the compact Messages layout and use its
**Conversations** back control before selecting a direct message. Opening a
project selects shared chat; Messages preserves that conversation, so the list
is hidden on a compact display until the person goes back. The fixture asserts
both the list entry and destination composer instead of assuming a wide sidebar
or changing the saved conversation.

The standard suite includes strict lint, nextest, doctests, installer/package
checks and release builds. Desktop CI packages and runs native workflow acceptance
on macOS and Linux; Windows builds and exercises the daemon/CLI over its native
named pipe and tests the core/host foundations. Equivalent package size, launch time, memory and CPU
measurements must accompany release decisions, using exact binary provenance.
See [DISTRIBUTION-SETUP.md](DISTRIBUTION-SETUP.md) for public release gates.

Mentioning an agent does not change recipients. Suggestions only name current
recipients.

The app keeps to each project's chat and direct messages: it has no Channels
screen, no channel creation or invitation, no **Reviews** or **Add members** in
a conversation's header and no `#all` or contested-room rows; the daemon and
CLI keep all of them (`agentdocker channels`, `agentdocker channel …`,
`agentdocker history <conversation>`). A notification about a channel or `#all`
message opens the direct conversation with its sender (an agent) or Messages,
with the history command in a toast; a reply typed into such a
notification is refused with the `agentdocker send --to …` command instead.

The new-conversation button keeps a compact width beside search; opening its form does not divide the search row into two equally wide controls. Its accessible name is “New message” (or “Close” for the open form).

Project pause forms retain a separate bounded draft for each project. Their
buttons and Enter action carry that project, and a unique request identity
distinguishes pause from resume and old replies from new ones. Refusal, full
queues and transport failures preserve the reason and release pending controls;
a lost reply is an uncertain outcome to check before retrying, not an automatic
resubmission. The pause reason and actions occupy separate rows on narrow
windows. A durable pause blocks new agent lease claims but does not stop a model
process or establish that every recipient has consumed the pause message.

Notification reply recovery forwarding reserves the full JSON byte budget for
16,000 reply characters, a 512-character reason and validated destination
metadata. Escaped control characters and Unicode cannot silently reduce that
limit. Both ends still reject oversized frames. A full recovery list shows a
200-character excerpt and preserves uncertain-delivery wording.

Usage reads carry request identities across project, range and grouping changes.
Duplicate refreshes share the outstanding read; superseded replies are ignored,
and a refused queue leaves the last totals visible with an explicit error.
Usage filters stack and totals become labelled cards when the workspace cannot
fit the table, including a wide project rail or increased text size. Each card
keeps all five counter categories and the unknown/partial markers visible;
the wide table remains available when at least 940 logical pixels fit beside
the rail.

The default startup smoke capture waits for a redraw after its first ready
snapshot, as scenario captures already do. Capturing in the same update that
changes Inbox to Messages can otherwise retain the old frame with its text
missing.
