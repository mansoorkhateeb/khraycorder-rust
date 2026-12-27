khraycorder 1.0.1 - the lean screen recorder for Windows

1. Run khraycorder.exe. It sits in the tray (check the ^ overflow area).
2. Left-click the tray icon to open the window; right-click for the menu.

Default hotkeys:
  Ctrl+Alt+R  start / stop recording
  Ctrl+Alt+P  pause / resume
  Ctrl+Alt+S  save the replay buffer

Recordings go to your Videos folder. Settings and logs live in
%APPDATA%\khraycorder. Needs Windows 10 1903+ and a display driven by an NVIDIA GPU with NVENC
or an Intel GPU with Quick Sync.

New PC? Open a terminal here and run:  khraycorder.exe --test-encoder

No installer, no network access. To uninstall, delete this folder and
%APPDATA%\khraycorder.

The exe is not code-signed: if SmartScreen warns, choose More info -> Run anyway.
