# Local Flow

Voice dictation for Windows. Tap a hotkey, talk, and clean, punctuated text gets pasted wherever your cursor is.

Speech-to-text runs **locally** on your GPU with Whisper (`large-v3-turbo`). A short Claude call then tidies the transcript:

- removes filler words (um, uh, like) and false starts
- applies self-corrections: *"meet at 3, oh wait, no, at 4"* becomes *"meet at 4"*
- fixes punctuation and capitalisation, and formats spoken lists
- fixes misheard words and names using what's on screen and your recent dictations
- English and Russian, never translated

It also has a **note-taker** that records your mic and system audio, transcribes both sides, and saves a Markdown summary.

## Usage

- **Dictate:** tap `Ctrl+Win` twice to start, once to finish. The text is pasted into the active window.
- **Notes:** start and stop from the tray icon or the app window.
- **Teach it:** in the History tab, edit a result the way it should have come out and click **Save fix**. Your last 20 fixes are given to Claude as examples, so it learns how you talk. They're stored locally in `data/fixes.jsonl`.
- **Your words:** put names and terms, one per line, in `data/words.txt` so Whisper spells them right.

## Setup

Requires Windows and Python 3.12+. An NVIDIA GPU is recommended; without one it falls back to a smaller CPU model.

```bat
python -m venv .venv
.venv\Scripts\pip install -r requirements.txt
setx ANTHROPIC_API_KEY "sk-ant-..."
run.bat
```

Without an API key, dictation still works, but you get the raw transcript with only um/uh removed.

Set `LOCAL_FLOW_MODEL` to use a different Claude model (default `claude-haiku-5-5`).

## Privacy

- Audio never leaves your machine. Whisper runs locally.
- For each dictation, the **transcript plus the active window's title and visible text** (up to 2,000 characters, read via UI Automation or Windows OCR) are sent to the Anthropic API for cleanup. Windows whose title contains bank, password, 1Password, Bitwarden, KeePass or PayPal have only their title sent, never their text.
- History, notes and logs are stored only in the local `data/` folder.

## License

MIT
