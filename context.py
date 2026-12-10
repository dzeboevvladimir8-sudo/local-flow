"""What's on screen when dictation starts: the window title plus its visible text.
Text comes from UI Automation; apps that expose too little (games, some Electron apps) are OCR'd
with Windows' built-in engine. Read once per dictation, kept in memory only."""
import asyncio, ctypes, time
import uiautomation as auto
from PIL import ImageGrab

LIMIT = 2000  # chars kept, from the end: chats put the newest text at the bottom
SKIP = ("bank", "password", "1password", "bitwarden", "keepass", "paypal", "local flow")  # never read these windows


def _uia_text(win, deadline):
    parts = []
    for c, _ in auto.WalkControl(win, maxDepth=60):
        if time.time() > deadline:
            break
        try:
            t = c.ControlTypeName
            if t in ("TextControl", "HyperlinkControl", "ListItemControl"):
                s = c.Name
            elif t in ("EditControl", "DocumentControl"):
                p = c.GetPattern(auto.PatternId.TextPattern)
                s = p.DocumentRange.GetText(20000) if p else c.GetValuePattern().Value
            else:
                continue
        except Exception:  # elements vanish mid-walk; skip them
            continue
        if s and s.strip() and (not parts or parts[-1] != s):
            parts.append(s.strip())
    return " ".join(parts)


def _ocr(rect):
    from winrt.windows.media.ocr import OcrEngine
    from winrt.windows.graphics.imaging import SoftwareBitmap, BitmapPixelFormat
    from winrt.windows.storage.streams import DataWriter
    img = ImageGrab.grab(bbox=(rect.left, rect.top, rect.right, rect.bottom), all_screens=True)
    w = DataWriter()
    w.write_bytes(img.convert("RGBA").tobytes("raw", "BGRA"))
    bmp = SoftwareBitmap.create_copy_from_buffer(w.detach_buffer(), BitmapPixelFormat.BGRA8, img.width, img.height)
    return asyncio.run(OcrEngine.try_create_from_user_profile_languages().recognize_async(bmp)).text


def grab(budget=1.5):
    """{'app': window title, 'text': its text (last LIMIT chars)}. Never raises; {} if nothing usable."""
    try:
        with auto.UIAutomationInitializerInThread():
            win = auto.ControlFromHandle(ctypes.windll.user32.GetForegroundWindow())
            if not win:
                return {}
            title = win.Name or ""
            if any(k in title.lower() for k in SKIP):
                return {"app": title}
            focused = auto.GetFocusedControl()
            if focused and focused.IsPassword:
                return {"app": title}
            text = _uia_text(win, time.time() + budget)
            rect = win.BoundingRectangle
            if len(text) < 200 and rect.width() > 50 and rect.height() > 50:
                text = _ocr(rect) or text
            return {"app": title, "text": text[-LIMIT:]}
    except Exception as e:
        print(f"Screen context failed ({e}).")
        return {}


if __name__ == "__main__":
    # self-check: python context.py  -> reads whatever window is in front after 3 s
    time.sleep(3)
    t = time.time()
    ctx = grab()
    print(f"{time.time() - t:.2f}s  app={ctx.get('app')!r}  {len(ctx.get('text', ''))} chars")
    assert "app" in ctx, "could not read the foreground window"
