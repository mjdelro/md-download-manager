fn main() {
    slint_build::compile("ui/main.slint").expect("failed to compile Slint UI");

    #[cfg(windows)]
    {
        let mut res = winres::WindowsResource::new();
        res.set_icon("../../assets/logo.ico")
            .set("ProductName", "MD Download Manager")
            .set("FileDescription", "Fast native multi-connection download manager")
            .set("CompanyName", "mjdelro")
            .set("LegalCopyright", "Copyright (c) 2026 mjdelro (MIT License)")
            .set("InternalName", "md-gui.exe")
            .set("OriginalFilename", "md-gui.exe");
        let _ = res.compile();
    }
}
