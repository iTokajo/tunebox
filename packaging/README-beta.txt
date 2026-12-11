YTMusic Standalone — beta

First launch
- Click "Sign in with Google", enter the code shown on google.com/device and
  pick your account. Google shows an "unverified app" screen: click
  Advanced -> Go to Tunebox. This is expected for this private beta.
- The first song after the very first launch takes a bit longer: the app
  downloads its streaming helpers once (yt-dlp and Deno, about 95 MB).
- Signed in with YouTube Premium, songs play in AAC 256 kbps; otherwise
  128 kbps. The current quality is shown under the play time.

macOS
- Unzip, move "YTMusic Standalone.app" to Applications.
- First open: right-click the app -> Open -> Open (the beta is not signed).

Windows
- Unzip anywhere and run "YTMusic Standalone.exe".
- If SmartScreen warns: More info -> Run anyway (the beta is not signed).

Linux (x86_64, glibc 2.35+: Ubuntu 22.04+, Debian 12+, Fedora 36+)
- Extract, then run ./install.sh (or just run ./ytmusic-standalone).
- Needs the usual desktop libraries: ALSA/PipeWire audio, fontconfig, D-Bus.

Keys: Space = play/pause, media keys work, Esc closes popups.
