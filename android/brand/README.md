# Media Core brand

The mark is the machined Graphite disc: a brushed-metal ring, a dark well and a bright hub. The apps draw it in code
(phone `Disc` in `Theme.kt`, Mac `DiscMark` in `Theme.swift`, the site's `.disc`). `make_icons.py` (Pillow) draws the
launcher icons for both Android apps (`ic_foreground.xml` / `ic_background.xml`, PNG fallbacks in `mipmap-*`) and the TV
banner (`app/src/main/res/drawable-xhdpi/banner.png`); `macos/scripts/make_icon.swift` draws the Mac icon from the same numbers.

`wordmark.svg` and `mark.svg` (and `make_logo.py <Montserrat[wght].ttf>`, which drew them and the old banner) are the
earlier blue-lamp logo, kept for reference; running `make_logo.py` again would overwrite the new banner.

Third-party:
- Source Sans 3, SIL Open Font License 1.1, Copyright 2010-2020 Adobe, with Reserved Font Name 'Source'. The TV app's type (`res/font/source_sans.ttf`, the variable font, weights 200-900); licence text in `android/app/brand-fonts-OFL.txt`.
- Inter, SIL Open Font License 1.1, Copyright 2016 The Inter Project Authors. The player's and the phone's type, and the site's (`res/font/inter.ttf`, `engine/web/fonts/inter.woff2`).
- Montserrat, SIL Open Font License 1.1, Copyright 2024 The Montserrat.Git Project Authors. Used only to draw the logo.
- Fluent UI System Icons, MIT License, Copyright (c) 2020 Microsoft Corporation. The TV's icons, and every icon on the phone and the web.
- hls.js, Apache License 2.0 (`engine/web/vendor/hls.LICENSE`). The web player's streaming engine.
