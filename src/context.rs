//! What's on screen when dictation starts: the window title plus its visible text.
//! Text comes from UI Automation; apps that expose too little (games, some Electron apps) are OCR'd
//! with Windows' built-in engine. Read once per dictation, kept in memory only.
use crate::{flow::last_chars, log};
use windows::{
    core::*,
    Graphics::Imaging::{BitmapPixelFormat, SoftwareBitmap},
    Media::Ocr::OcrEngine,
    Storage::Streams::DataWriter,
    Win32::{Foundation::*, Graphics::Gdi::*, System::Com::*, UI::Accessibility::*, UI::WindowsAndMessaging::GetForegroundWindow},
};

#[derive(Default, Clone, Debug)]
pub struct Ctx { pub app: String, pub text: String }

const LIMIT: usize = 2000; // chars kept, from the end: chats put the newest text at the bottom
const SKIP: [&str; 7] = ["bank", "password", "1password", "bitwarden", "keepass", "paypal", "local flow"]; // never read these

/// Never fails; an empty Ctx if nothing usable.
pub fn grab() -> Ctx {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        try_grab().unwrap_or_else(|e| { log(&format!("Screen context failed ({e}).")); Ctx::default() })
    }
}

unsafe fn try_grab() -> Result<Ctx> {
    let uia: IUIAutomation = CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)?;
    let hwnd = GetForegroundWindow();
    if hwnd.0.is_null() { return Ok(Ctx::default()); }
    let win = uia.ElementFromHandle(hwnd)?;
    let app = win.CurrentName()?.to_string();
    let lower = app.to_lowercase();
    if SKIP.iter().any(|k| lower.contains(k)) { return Ok(Ctx { app, text: String::new() }); }
    if let Ok(f) = uia.GetFocusedElement() {
        if f.CurrentIsPassword().map_or(false, |b| b.as_bool()) { return Ok(Ctx { app, text: String::new() }); }
    }
    let mut text = uia_text(&uia, &win)?;
    let r = win.CurrentBoundingRectangle()?;
    if text.chars().count() < 200 && r.right - r.left > 50 && r.bottom - r.top > 50 {
        match ocr(r) {
            Ok(t) if !t.is_empty() => text = t,
            Ok(_) => {}
            Err(e) => log(&format!("OCR failed ({e}).")),
        }
    }
    Ok(Ctx { app, text: last_chars(&text, LIMIT).to_string() })
}

/// All text-bearing elements in document order, fetched in one cross-process call.
unsafe fn uia_text(uia: &IUIAutomation, win: &IUIAutomationElement) -> Result<String> {
    let req = uia.CreateCacheRequest()?;
    req.AddProperty(UIA_NamePropertyId)?;
    req.AddProperty(UIA_ControlTypePropertyId)?;
    let all = win.FindAllBuildCache(TreeScope_Descendants, &uia.ControlViewCondition()?, &req)?;
    let mut parts: Vec<String> = Vec::new();
    for i in 0..all.Length()? {
        let Ok(e) = all.GetElement(i) else { continue };
        let t = e.CachedControlType().unwrap_or_default();
        let s = if t == UIA_TextControlTypeId || t == UIA_HyperlinkControlTypeId || t == UIA_ListItemControlTypeId {
            e.CachedName().map(|b| b.to_string()).unwrap_or_default()
        } else if t == UIA_EditControlTypeId || t == UIA_DocumentControlTypeId {
            edit_text(&e)
        } else { continue };
        let s = s.trim();
        if !s.is_empty() && parts.last().map_or(true, |p| p != s) { parts.push(s.to_string()); }
    }
    Ok(parts.join(" "))
}

unsafe fn edit_text(e: &IUIAutomationElement) -> String {
    if let Ok(p) = e.GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId) {
        if let Ok(s) = p.DocumentRange().and_then(|r| r.GetText(20000)) { return s.to_string(); }
    }
    e.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
        .and_then(|p| p.CurrentValue()).map(|b| b.to_string()).unwrap_or_default()
}

unsafe fn ocr(r: RECT) -> Result<String> {
    let (w, h) = (r.right - r.left, r.bottom - r.top);
    let screen = GetDC(None);
    let mem = CreateCompatibleDC(screen);
    let bmp = CreateCompatibleBitmap(screen, w, h);
    let old = SelectObject(mem, bmp);
    let copied = BitBlt(mem, 0, 0, w, h, screen, r.left, r.top, SRCCOPY);
    let mut bi = BITMAPINFO { bmiHeader: BITMAPINFOHEADER {
        biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32, biWidth: w, biHeight: -h, biPlanes: 1,
        biBitCount: 32, biCompression: BI_RGB.0, ..Default::default() }, ..Default::default() };
    let mut px = vec![0u8; (w * h * 4) as usize];
    GetDIBits(mem, bmp, 0, h as u32, Some(px.as_mut_ptr() as _), &mut bi, DIB_RGB_COLORS);
    SelectObject(mem, old);
    let _ = DeleteObject(bmp);
    let _ = DeleteDC(mem);
    ReleaseDC(None, screen);
    copied?;
    for p in px.chunks_mut(4) { p[3] = 255; } // GDI leaves alpha at 0
    let wr = DataWriter::new()?;
    wr.WriteBytes(&px)?;
    let bmp = SoftwareBitmap::CreateCopyFromBuffer(&wr.DetachBuffer()?, BitmapPixelFormat::Bgra8, w, h)?;
    Ok(OcrEngine::TryCreateFromUserProfileLanguages()?.RecognizeAsync(&bmp)?.get()?.Text()?.to_string())
}
