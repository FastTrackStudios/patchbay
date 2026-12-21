---
"fts-patchbay" = "minor"
"patchbay" = "minor"
"patchbay-antelope" = "minor"
"patchbay-apollo" = "minor"
"patchbay-yamaha-tf" = "minor"
---

Added level meters for the Galaxy32, Apollos and TF in one shape (`patchbay device meters <id>`, `patchbay meters`, the device_meters RPCs, signal/clip dots on the Mix page), on demand so an idle engine meters nothing; the Galaxy32 mirror refresh reads routing every 5 s and the notified sections once a minute, 295 requests a minute instead of 812 (patchbay)
