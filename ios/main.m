/*
 * iOS host bootstrap for the Choreographr GUI.
 *
 * OWNERSHIP OF LAUNCH: winit 0.30's iOS event loop *itself* calls
 * UIApplicationMain from EventLoop::run_app, and it asserts at that point that
 * UIApplication::sharedApplication is still nil ("`EventLoop` cannot be `run`
 * after a call to `UIApplicationMain` on iOS"). It deliberately passes None
 * for both the application class and the delegate, so the embedder can supply
 * a custom delegate via Info.plist if needed — no delegate is required for a
 * plain app.
 *
 * That means this bootstrap must NOT call UIApplicationMain: `main()` simply
 * hands control to the Rust staticlib immediately. The Slint app (winit +
 * Skia on Metal) creates its event loop on the main thread, run_app starts
 * UIApplicationMain itself, and the Rust side creates the Slint window. All
 * UI-relevant UIKit init (winit issue #1705) has happened by the time the
 * window is created. The scene lifecycle is declared in Info.plist: its
 * UIApplicationSceneManifest names Slint's SlintWindowSceneDelegate, the
 * window scene delegate the winit iOS backend registers during platform init.
 *
 * The staticlib is produced by scripts/build-ios.sh from the workspace rlib;
 * link it into this app target via the Xcode project (project.yml).
 */

/* Provided by the Rust staticlib (choreo-gui, cfg(target_os = "ios")). */
extern void choreo_gui_ios_main(void);

int main(int argc, char *argv[]) {
    /* argc/argv are forwarded implicitly: winit's EventLoop::run pulls them
     * from _NSGetArgc/_NSGetArgv when it calls UIApplicationMain. */
    (void)argc;
    (void)argv;
    choreo_gui_ios_main();
    return 0;
}
