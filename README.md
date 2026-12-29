# Local Flow

Voice dictation for Windows. Tap a hotkey, talk, and clean, punctuated text gets pasted wherever your cursor is.

Speech-to-text runs **locally** on your GPU with Whisper (`large-v3-turbo` on whisper.cpp). It's a small native Rust app: it opens instantly and idles at about 85 MB. A short Claude call then tidies the transcript:

- removes filler words (um, uh, like) and false starts
- applies self-corrections: *"meet at 3, oh wait, no, at 4"* becomes *"meet at 4"*
- fixes punctuation and capitalisation, and formats spoken lists
- fixes misheard words and names using what's on screen and your recent dictations
- English and Russian, never translated

It also has a **note-taker** that records your mic and system audio, transcribes both sides, and saves a Markdown summary.

## Usage

- **Dictate:** tap `Ctrl+Win` twice to start, once to finish. The text is pasted into the active window.
- **Homework:** tap `Alt+Win` twice, say *"homework for this lesson, exercises 4 to 9, due Thursday"*, tap once to finish.
  Claude works out which lesson just ended and adds an all-day `HW ...` event on the due date in Google Calendar.
- **Schedule:** tap `Shift+Win` twice, say *"maths moves from Tuesday to Thursday this week"*, tap once to finish.
  Claude edits that one lesson in Google Calendar (move, cancel, or add a one-off); the other weeks stay as they are.
  When a lesson moves to another day, its `HW ...` homework moves with it.
- **Notes:** start and stop from the tray icon or the app window.
- **Teach it:** in the History tab, edit a result the way it should have come out and click **Save fix**. Your last 20 fixes are given to Claude as examples, so it learns how you talk. They're stored locally in `data/fixes.jsonl`.
- **Your words:** put names and terms, one per line, in `data/words.txt` so Whisper spells them right.

## Setup

Requires Windows. Any GPU with Vulkan (NVIDIA, AMD, Intel) is used automatically; without one it runs on the CPU, slower.

Build tools (once), in a new terminal afterwards:

```bat
winget install Rustlang.Rustup Kitware.CMake KhronosGroup.VulkanSDK LLVM.LLVM
```

You also need Visual Studio Build Tools with the C++ workload.

Models, into `models/`:

```bat
curl -L -o models/ggml-large-v3-turbo-q8_0.bin https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-large-v3-turbo-q8_0.bin
curl -L -o models/ggml-silero-v5.1.2.bin https://huggingface.co/ggml-org/whisper-vad/resolve/main/ggml-silero-v5.1.2.bin
```

Build and run:

```bat
set LIBCLANG_PATH=C:\Program Files\LLVM\bin
cargo build --release
setx ANTHROPIC_API_KEY "sk-ant-..."
run.bat
```

The build goes to `C:\lfb` (set in `.cargo/config.toml`): whisper.cpp's Vulkan build fails on long paths.
The first launch takes about 15 s while the GPU driver compiles shaders; after that the model is ready in under 2 s.

To dictate into apps running as administrator, Local Flow must run elevated too (Windows hides
an admin window's keys from normal apps). Two scheduled tasks do that without a UAC prompt:
`LocalFlow` (for shortcuts: `schtasks.exe /run /tn LocalFlow`) and `LocalFlow Startup` (same exe with
`--hidden`; "Start with Windows" in the tray menu runs it). Create both with "Run with highest privileges".

Without an API key, dictation still works, but you get the raw transcript with only um/uh removed.

Set `LOCAL_FLOW_MODEL` to use a different Claude model (default `claude-haiku-5-5`).

Tests: `cargo test --release` (the live ones, which call Claude, read the screen and transcribe `data/last.wav`: add `-- --ignored`).

### Homework notes

These use your Claude plan, not the API key: they run the [Claude Code](https://claude.com/claude-code) CLI, which must be signed
in with claude.ai and have the Google Calendar connector on. Lessons need to be in your calendar. A note is written to
`data/homework/` first and retried every 10 minutes until the calendar confirms it.

### Schedule changes

Same setup as homework notes. A change that fails is not retried, so nothing moves later by surprise: say it again.
What was said and what changed are in `data/log.txt`.

## Privacy

- Audio never leaves your machine. Whisper runs locally.
- For each dictation, the **transcript plus the active window's title and visible text** (up to 2,000 characters, read via UI Automation or Windows OCR) are sent to the Anthropic API for cleanup. Windows whose title contains bank, password, 1Password, Bitwarden, KeePass or PayPal have only their title sent, never their text.
- For each homework note, the transcript goes to Claude, which reads your calendar events around that time and the due date.
- For each schedule change, the transcript goes to Claude, which reads your calendar events on the days involved.
- History, notes and logs are stored only in the local `data/` folder.

## License

MIT
