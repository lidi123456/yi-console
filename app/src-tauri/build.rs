fn main() {
    // QR pairing opens the camera in the page via getUserMedia (QrScanner.tsx); when the WebView needs the camera, wry asks the system for
    // the CAMERA permission, which is denied outright if the manifest doesn't declare it. gen/android is generated and not checked in, so we add it here:
    // during tauri android build, TAURI_ANDROID_PROJECT_PATH points to gen/android; running again replaces the same block.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("android") {
        println!("cargo:rerun-if-env-changed=TAURI_ANDROID_PROJECT_PATH");
        if let Some(dir) = std::env::var_os("TAURI_ANDROID_PROJECT_PATH") {
            let root = std::path::Path::new(&dir);
            // After re-running tauri android init the manifest is new, so the cached build-script result can't be reused
            let manifest = root.join("app/src/main/AndroidManifest.xml");
            println!("cargo:rerun-if-changed={}", manifest.display());

            // Allow cleartext http:// traffic in the in-app WebView (e.g. forwarded localhost dev servers and internal HTTP links)
            let xml_dir = root.join("app/src/main/res/xml");
            let nsc_path = xml_dir.join("network_security_config.xml");
            println!("cargo:rerun-if-changed={}", nsc_path.display());
            let nsc_xml = concat!(
                "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n",
                "<network-security-config>\n",
                "  <base-config cleartextTrafficPermitted=\"true\" />\n",
                "</network-security-config>\n",
            );
            if std::fs::read_to_string(&nsc_path).ok().as_deref() != Some(nsc_xml) {
                std::fs::create_dir_all(&xml_dir).expect("failed to create res/xml directory");
                std::fs::write(&nsc_path, nsc_xml).expect("failed to write network_security_config.xml");
            }
            // Copy localized Android string resources (values / values-zh) into gen/android
            let res_src = std::path::Path::new("android/res");
            for sub in ["values", "values-zh"] {
                let src_file = res_src.join(sub).join("strings_yi.xml");
                println!("cargo:rerun-if-changed={}", src_file.display());
                if let Ok(content) = std::fs::read_to_string(&src_file) {
                    let dst_dir = root.join("app/src/main/res").join(sub);
                    let dst_file = dst_dir.join("strings_yi.xml");
                    if std::fs::read_to_string(&dst_file).ok().as_deref() != Some(content.as_str()) {
                        std::fs::create_dir_all(&dst_dir).expect("failed to create Android res values dir");
                        std::fs::write(&dst_file, content).expect("failed to write Android strings_yi.xml");
                    }
                }
            }
        }
        tauri_utils::build::update_android_manifest(
            "yi-console-camera",
            "manifest",
            [
                r#"<uses-permission android:name="android.permission.CAMERA" />"#,
                r#"<uses-feature android:name="android.hardware.camera.any" android:required="false" />"#,
            ]
            .join("\n"),
        )
        .expect("failed to update AndroidManifest.xml");
        // Self-update (MainActivity.kt) hands the downloaded APK to the system installer, which needs this permission
        tauri_utils::build::update_android_manifest(
            "yi-console-update",
            "manifest",
            r#"<uses-permission android:name="android.permission.REQUEST_INSTALL_PACKAGES" />"#.to_string(),
        )
        .expect("failed to update AndroidManifest.xml");
        // Dual-process background service (BackgroundService.kt) & notifications
        tauri_utils::build::update_android_manifest(
            "yi-console-background",
            "manifest",
            [
                r#"<uses-permission android:name="android.permission.POST_NOTIFICATIONS" />"#,
                r#"<uses-permission android:name="android.permission.FOREGROUND_SERVICE" />"#,
                r#"<uses-permission android:name="android.permission.FOREGROUND_SERVICE_REMOTE_MESSAGING" />"#,
                r#"<uses-permission android:name="android.permission.REQUEST_IGNORE_BATTERY_OPTIMIZATIONS" />"#,
                r#"<uses-permission android:name="android.permission.WAKE_LOCK" />"#,
                r#"<uses-permission android:name="android.permission.ACCESS_NETWORK_STATE" />"#,
            ]
            .join("\n"),
        )
        .expect("failed to update AndroidManifest.xml");
        tauri_utils::build::update_android_manifest(
            "yi-console-bg-service",
            "application",
            r#"<service android:name=".BackgroundService" android:process=":background" android:foregroundServiceType="remoteMessaging" android:exported="false" />"#.to_string(),
        )
        .expect("failed to update AndroidManifest.xml");

        if let Some(dir) = std::env::var_os("TAURI_ANDROID_PROJECT_PATH") {
            let manifest_path = std::path::Path::new(&dir).join("app/src/main/AndroidManifest.xml");
            if manifest_path.exists() {
                let mut manifest = std::fs::read_to_string(&manifest_path).expect("failed to read AndroidManifest.xml");
                let mut changed = false;
                if !manifest.contains("android:networkSecurityConfig=") {
                    if let Some(app_start) = manifest.find("<application") {
                        if let Some(rel_end) = manifest[app_start..].find('>') {
                            let tag_end = app_start + rel_end;
                            let mut patched = String::with_capacity(manifest.len() + 80);
                            patched.push_str(&manifest[..tag_end]);
                            patched.push_str("\n        android:networkSecurityConfig=\"@xml/network_security_config\"");
                            patched.push_str(&manifest[tag_end..]);
                            manifest = patched;
                            changed = true;
                        }
                    }
                }
                let mut pos = 0;
                while let Some(rel_act) = manifest[pos..].find("<activity") {
                    let act_start = pos + rel_act;
                    let Some(rel_end) = manifest[act_start..].find('>') else { break };
                    let tag_end = act_start + rel_end;
                    let tag = &manifest[act_start..tag_end];
                    if tag.contains("MainActivity") {
                        if !tag.contains("android:launchMode=") {
                            let mut patched = String::with_capacity(manifest.len() + 64);
                            patched.push_str(&manifest[..tag_end]);
                            patched.push_str("\n            android:launchMode=\"singleTop\"");
                            patched.push_str(&manifest[tag_end..]);
                            manifest = patched;
                            changed = true;
                        }
                        break;
                    }
                    pos = tag_end + 1;
                }
                if changed {
                    std::fs::write(&manifest_path, manifest).expect("failed to write AndroidManifest.xml");
                }
            }
        }
    }
    tauri_build::build()
}
