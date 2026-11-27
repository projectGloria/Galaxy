fn main() {
    println!("cargo:rerun-if-changed=Galaxy.ico");
    #[cfg(windows)]
    {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("Galaxy.ico");
        // Without these, winresource uses the Cargo description, which Windows then shows as the app name.
        res.set("FileDescription", "Galaxy");
        res.set("ProductName", "Galaxy");
        res.set("CompanyName", "Project Gloria");
        if let Err(e) = res.compile() {
            println!("cargo:warning=icon not embedded: {e}");
        }
    }
}
