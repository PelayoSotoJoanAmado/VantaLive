# Midulive Windows — Feature Verification Map

| Feature | File | Verification mode |
|---|---|---|
| Real 1080p Screen + System Audio MP4 Recording | [display-av-recording.md](display-av-recording.md) | `verify.py --drive-av` |
| Native Windows v1 UI + Live Preview Recording | [windows-ui-recorder.md](windows-ui-recorder.md) | `verify.py --smoke-ui` |
| Synthetic GPU H.264 Hardware Encode Selftest | [synthetic-gpu-selftest.md](synthetic-gpu-selftest.md) | `verify.py --drive-synthetic` |
| Portable Core & Platform Unit Suite | [portable-core-tests.md](portable-core-tests.md) | `verify.py --unit` |
