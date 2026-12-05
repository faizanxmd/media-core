# Media Core brand

The mark is the machined Graphite disc: a brushed-metal ring, a dark well, and a glowing blue core. The apps draw it in code (`Disc` in `android/phone`, `DiscMark` in `macos`, `.disc` in `player/server/src/web.html`). `make_icons.py` (Pillow) generates the Android launcher icons (`ic_foreground.xml` / `ic_background.xml`, PNG fallbacks in `mipmap-*`) and the TV banner (`android/app/src/main/res/drawable-xhdpi/banner.png`); `macos/scripts/make_icon.swift` generates the Mac app icon from the same geometry.

## Third-party licenses

- Source Sans 3, SIL Open Font License 1.1, Copyright 2010-2020 Adobe, with Reserved Font Name 'Source'. Used in `android/app` (`res/font/source_sans.ttf`); licence text in `android/app/brand-fonts-OFL.txt`.
- Inter, SIL Open Font License 1.1, Copyright 2016 The Inter Project Authors. Used in `android/phone` and `android/app` (`res/font/inter.ttf`).
- Fluent UI System Icons, MIT License, Copyright (c) 2020 Microsoft Corporation. Used for app icons.
