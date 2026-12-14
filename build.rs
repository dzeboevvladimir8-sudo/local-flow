fn main() {
    // exe icon (resource 1): Explorer, shortcuts, taskbar and Alt-Tab all read it
    embed_resource::compile("local-flow.rc", embed_resource::NONE).manifest_optional().unwrap();
}
