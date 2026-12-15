---
"fts-patchbay" = "minor"
"patchbay" = "minor"
---

Mix sources can be voice-processed before they are summed: an input source (a microphone) can be echo-cancelled against what the Mac plays (WebRTC AEC3, so a call can run on speakers), denoised (DeepFilterNet 3, or WebRTC noise suppression) and levelled (WebRTC AGC2) on its own worker thread, the mix IO thread still lock- and allocation-free. patchbay mix process <mix> <index> voice|voice-light|off, --process on mix create / add-source, a voice chip on input strips; saved mixes load unchanged.
