package main

import (
	"context"
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

func pst(idx int, typ, codec, lang string, ch, def int, title string) probeStream {
	var s probeStream
	s.Index, s.Type, s.Codec, s.Channels = idx, typ, codec, ch
	s.Tags.Language, s.Tags.Title = lang, title
	s.Disp.Default = def
	return s
}

func video0() probeStream { return pst(0, "video", "hevc", "", 0, 1, "") }

func TestPlanStandardize(t *testing.T) {
	t.Run("already clean", func(t *testing.T) {
		sp, err := planStandardize([]probeStream{video0(), pst(1, "audio", "aac", "eng", 2, 1, ""), pst(2, "subtitle", "subrip", "eng", 0, 0, "")}, "mkv", nil)
		if err != nil || sp.Needed {
			t.Fatalf("want no-op, got %+v %v", sp, err)
		}
		if stdPlanSummary(sp) != "Already standard" {
			t.Fatal(stdPlanSummary(sp))
		}
	})
	t.Run("truehd only", func(t *testing.T) {
		sp, _ := planStandardize([]probeStream{video0(), pst(1, "audio", "truehd", "eng", 8, 1, "")}, "mkv", nil)
		if !sp.Needed || len(sp.KeptAudio) != 1 || len(sp.AACSources) != 1 || sp.AACSources[0].Index != 1 {
			t.Fatalf("%+v", sp)
		}
		if got := stdPlanSummary(sp); got != "Adds Stereo (AAC) backup" {
			t.Fatal(got)
		}
	})
	t.Run("dual audio", func(t *testing.T) {
		sp, _ := planStandardize([]probeStream{video0(), pst(1, "audio", "eac3", "tam", 6, 1, ""), pst(2, "audio", "truehd", "en", 8, 0, ""),
			pst(3, "audio", "ac3", "eng", 6, 0, "Director's commentary")}, "mkv", nil)
		if len(sp.KeptAudio) != 3 || len(sp.AACSources) != 2 || sp.AACSources[0].Index != 1 || sp.AACSources[1].Index != 2 {
			t.Fatalf("%+v", sp.AACSources)
		}
	})
	t.Run("best track per language", func(t *testing.T) {
		sp, _ := planStandardize([]probeStream{video0(), pst(1, "audio", "ac3", "eng", 6, 0, ""), pst(2, "audio", "truehd", "eng", 8, 0, "")}, "mkv", nil)
		if len(sp.AACSources) != 1 || sp.AACSources[0].Index != 2 {
			t.Fatalf("%+v", sp.AACSources)
		}
	})
	t.Run("language with aac already", func(t *testing.T) {
		sp, _ := planStandardize([]probeStream{video0(), pst(1, "audio", "dts", "eng", 6, 1, ""), pst(2, "audio", "aac", "en-US", 2, 0, "")}, "mkv", nil)
		if sp.Needed {
			t.Fatalf("%+v", sp)
		}
	})
	t.Run("many dubs", func(t *testing.T) {
		sp, _ := planStandardize([]probeStream{video0(), pst(1, "audio", "eac3", "hin", 6, 0, ""), pst(2, "audio", "eac3", "tam", 6, 0, ""),
			pst(3, "audio", "eac3", "tel", 6, 0, ""), pst(4, "audio", "truehd", "eng", 8, 1, "")}, "mkv", nil)
		if len(sp.KeptAudio) != 4 || len(sp.AACSources) != 1 || sp.AACSources[0].Index != 4 {
			t.Fatalf("%+v", sp)
		}
	})
	t.Run("manual", func(t *testing.T) {
		streams := []probeStream{video0(), pst(1, "audio", "truehd", "eng", 8, 1, ""), pst(2, "audio", "ac3", "fra", 6, 0, ""),
			pst(3, "subtitle", "subrip", "eng", 0, 0, ""), pst(4, "subtitle", "subrip", "fra", 0, 0, "")}
		sp, err := planStandardize(streams, "mkv", &TrackPlan{Manual: true, Audio: []int{1}, Subs: []int{4}})
		if err != nil || len(sp.KeptAudio) != 1 || len(sp.KeptSubs) != 1 || sp.KeptSubs[0].Index != 4 || sp.Dropped != 2 || !sp.Needed {
			t.Fatalf("%+v %v", sp, err)
		}
		sp, _ = planStandardize(streams, "mkv", &TrackPlan{Manual: true, Audio: []int{1, 2}, Subs: []int{}})
		if len(sp.KeptSubs) != 0 || sp.Dropped != 2 {
			t.Fatalf("%+v", sp)
		}
		if _, err := planStandardize(streams, "mkv", &TrackPlan{Manual: true, Subs: []int{3}}); err == nil || !strings.Contains(err.Error(), "audio track") {
			t.Fatalf("want an error for no audio, got %v", err)
		}
	})
	t.Run("subtitles", func(t *testing.T) {
		sp, _ := planStandardize([]probeStream{video0(), pst(1, "audio", "aac", "eng", 2, 1, ""), pst(2, "subtitle", "ass", "eng", 0, 0, ""),
			pst(3, "subtitle", "webvtt", "fra", 0, 0, ""), pst(4, "subtitle", "hdmv_pgs_subtitle", "eng", 0, 0, "")}, "mkv", nil)
		if !sp.Needed || sp.SubsFixed != 2 || strings.Join(sp.SubCodec, ",") != "srt,srt,copy" {
			t.Fatalf("%+v", sp)
		}
		if got := stdPlanSummary(sp); got != "Normalizes 2 subtitles" {
			t.Fatal(got)
		}
	})
	t.Run("mp4 stays mp4", func(t *testing.T) {
		sp, _ := planStandardize([]probeStream{pst(0, "video", "h264", "", 0, 1, ""), pst(1, "audio", "ac3", "eng", 6, 1, ""),
			pst(2, "subtitle", "mov_text", "eng", 0, 0, "")}, "mp4", nil)
		if sp.OutExt != "mp4" || len(sp.AACSources) != 1 || sp.SubsFixed != 0 || sp.Remux {
			t.Fatalf("%+v", sp)
		}
	})
	t.Run("mp4 with pgs or truehd becomes mkv", func(t *testing.T) {
		for _, s := range []probeStream{pst(2, "subtitle", "hdmv_pgs_subtitle", "eng", 0, 0, ""), pst(2, "audio", "truehd", "eng", 8, 0, "")} {
			sp, _ := planStandardize([]probeStream{pst(0, "video", "h264", "", 0, 1, ""), pst(1, "audio", "aac", "eng", 2, 1, ""), s}, "mp4", nil)
			if sp.OutExt != "mkv" || !sp.Remux || !sp.Needed {
				t.Fatalf("%s: %+v", s.Codec, sp)
			}
		}
	})
	t.Run("no video", func(t *testing.T) {
		sp, err := planStandardize([]probeStream{pst(0, "audio", "flac", "", 2, 1, "")}, "flac", nil)
		if err != nil || sp.Needed {
			t.Fatalf("%+v %v", sp, err)
		}
	})
}

func TestNormLang(t *testing.T) {
	for in, want := range map[string]string{"en": "eng", "ENG": "eng", "en-US": "eng", "fre": "fra", "fr_CA": "fra", "ger": "deu",
		"chi": "zho", "dut": "nld", "ta": "tam", "und": "", "": "", "swe": "swe"} {
		if got := normLang(in); got != want {
			t.Errorf("normLang(%q) = %q, want %q", in, got, want)
		}
	}
}

func TestDecodeSubBytes(t *testing.T) {
	if got := decodeSubBytes([]byte("\xEF\xBB\xBFhi")); got != "hi" {
		t.Errorf("utf-8 bom: %q", got)
	}
	if got := decodeSubBytes([]byte{0xFF, 0xFE, 'h', 0, 0xE9, 0}); got != "hé" {
		t.Errorf("utf-16le: %q", got)
	}
	if got := decodeSubBytes([]byte{0xFE, 0xFF, 0, 'h', 0, 0xE9}); got != "hé" {
		t.Errorf("utf-16be: %q", got)
	}
	if got := decodeSubBytes([]byte("it\x92s \x93caf\xe9\x94")); got != "it’s “café”" {
		t.Errorf("cp1252: %q", got)
	}
	if got := decodeSubBytes([]byte("déjà")); got != "déjà" {
		t.Errorf("utf-8: %q", got)
	}
}

func TestCleanSRTText(t *testing.T) {
	in := "1\r\n00:00:01,000 --> 00:00:02,000\r\n<font color=\"#ffff00\">{\\an8}Hello</font> {\\i1}there{\\i0}\r\n\r\n2\r00:00:03,000 --> 00:00:04,000\r<i>ok</i>"
	want := "1\n00:00:01,000 --> 00:00:02,000\nHello <i>there</i>\n\n2\n00:00:03,000 --> 00:00:04,000\n<i>ok</i>\n"
	if got := cleanSRTText(in); got != want {
		t.Fatalf("got %q\nwant %q", got, want)
	}
}

func TestMainAudioFor(t *testing.T) {
	audio := []probeStream{pst(1, "audio", "truehd", "eng", 8, 1, ""), pst(2, "audio", "dts", "fra", 6, 0, ""), pst(3, "audio", "aac", "en", 2, 0, stdAACTitle)}
	if got := mainAudioFor(audio, parseCaps("h264,aac,mp3,opus,flac")); got != 2 {
		t.Fatalf("chrome: got %d, want the AAC copy (2)", got)
	}
	if got := mainAudioFor(audio, parseCaps("h264,aac,truehd")); got != 2 { // truehd never copies into HLS
		t.Fatalf("got %d", got)
	}
	if got := mainAudioFor([]probeStream{pst(1, "audio", "eac3", "eng", 6, 1, ""), audio[2]}, parseCaps("aac,eac3")); got != 0 {
		t.Fatalf("safari keeps the main track: got %d", got)
	}
}

func TestStreamInfos(t *testing.T) {
	sdh := pst(2, "subtitle", "subrip", "eng", 0, 0, "English SDH")
	forced := pst(3, "subtitle", "hdmv_pgs_subtitle", "eng", 0, 0, "")
	forced.Disp.Forced = 1
	acc := pst(4, "subtitle", "subrip", "oci", 0, 0, "Occitan")
	got := streamInfos([]probeStream{video0(), pst(1, "audio", "truehd", "eng", 8, 1, ""), sdh, forced, acc})
	if len(got) != 4 || got[0].Label != "TrueHD 7.1" || got[0].LangName != "English" || !got[0].Default {
		t.Fatalf("%+v", got)
	}
	if !got[1].SDH || got[1].Label != "SRT" || got[2].Label != "PGS (picture)" || !got[2].Picture || !got[2].Forced || got[3].SDH {
		t.Fatalf("%+v", got[1:])
	}
}

func needFF(t *testing.T) {
	t.Helper()
	for _, x := range []string{"ffmpeg", "ffprobe"} {
		if _, err := exec.LookPath(x); err != nil {
			t.Skip("no " + x)
		}
	}
}

func ffrun(t *testing.T, args ...string) {
	t.Helper()
	if out, err := exec.Command("ffmpeg", append([]string{"-v", "error", "-y"}, args...)...).CombinedOutput(); err != nil {
		t.Skipf("ffmpeg can't make a clip: %s", out)
	}
}

const testASS = `[Script Info]
ScriptType: v4.00+

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,Arial,20,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,1,0,2,10,10,10,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:00.50,0:00:01.50,Default,,0,0,0,,{\i1}Hello{\i0} there
`

func stdTestEngine(t *testing.T, id string) jobCtx {
	e := testEngine(t)
	e.store.Add(&Job{ID: id, State: Processing, Log: []string{}})
	return jobCtx{e, id}
}

func TestStandardizeFileMKV(t *testing.T) {
	needFF(t)
	oldM := Media
	Media = t.TempDir()
	defer func() { Media = oldM }()
	dir := filepath.Join(Media, "Movies", "S (2020)")
	os.MkdirAll(dir, 0o755)
	ass := filepath.Join(t.TempDir(), "in.ass")
	os.WriteFile(ass, []byte(testASS), 0o644)
	src := filepath.Join(dir, "S (2020).mkv")
	ffrun(t, "-f", "lavfi", "-i", "testsrc2=size=320x180:rate=24", "-f", "lavfi", "-i", "sine=frequency=440", "-i", ass, "-t", "3",
		"-map", "0:v", "-map", "1:a", "-map", "2:s", "-c:v", "libx264", "-preset", "ultrafast", "-pix_fmt", "yuv420p",
		"-c:a", "ac3", "-ac", "6", "-c:s", "ass", "-metadata:s:a:0", "language=eng", src)
	srcDur := duration(context.Background(), src)

	c := stdTestEngine(t, "std1")
	got, err := standardizeFile(context.Background(), c, src, nil)
	if err != nil || got != src {
		t.Fatalf("standardizeFile: %q %v", got, err)
	}
	streams, err := probeStreams(context.Background(), got)
	if err != nil {
		t.Fatal(err)
	}
	var v, a, s []probeStream
	for _, st := range streams {
		switch st.Type {
		case "video":
			v = append(v, st)
		case "audio":
			a = append(a, st)
		case "subtitle":
			s = append(s, st)
		}
	}
	if len(v) != 1 || v[0].Codec != "h264" {
		t.Fatalf("video: %+v", v)
	}
	if len(a) != 2 || a[0].Codec != "ac3" || a[0].Channels != 6 || a[0].Disp.Default != 1 {
		t.Fatalf("original audio: %+v", a)
	}
	if a[1].Codec != "aac" || a[1].Channels != 2 || a[1].Disp.Default != 0 || a[1].Tags.Title != stdAACTitle || a[1].Tags.Language != "eng" {
		t.Fatalf("aac copy: %+v", a[1])
	}
	if rate := ffprobe(context.Background(), got, "-select_streams", "a:1", "-show_entries", "stream=sample_rate"); rate != "48000" {
		t.Fatalf("aac rate %s", rate)
	}
	if len(s) != 1 || s[0].Codec != "subrip" {
		t.Fatalf("subs: %+v", s)
	}
	if d := duration(context.Background(), got); d-srcDur > 1 || srcDur-d > 1 {
		t.Fatalf("duration %f vs %f", d, srcDur)
	}
	if _, err := os.Stat(filepath.Join(dir, ".standardize")); !os.IsNotExist(err) {
		t.Fatal("work folder left behind")
	}

	before, _ := os.Stat(got)
	again, err := standardizeFile(context.Background(), c, got, nil)
	after, _ := os.Stat(got)
	if err != nil || again != got || !after.ModTime().Equal(before.ModTime()) {
		t.Fatalf("second run should do nothing: %v, mtime %v -> %v", err, before.ModTime(), after.ModTime())
	}
}

func TestStandardizeFileMP4(t *testing.T) {
	needFF(t)
	oldM := Media
	Media = t.TempDir()
	defer func() { Media = oldM }()
	dir := filepath.Join(Media, "Movies", "M (2020)")
	os.MkdirAll(dir, 0o755)
	src := filepath.Join(dir, "M (2020).mp4")
	makeClip(t, src, "3", "-c:a", "ac3")

	var moved bool
	c := stdTestEngine(t, "std2")
	c.e.onMoved = func(from, to string) { moved = true }
	got, err := standardizeFile(context.Background(), c, src, nil)
	if err != nil || got != src || moved {
		t.Fatalf("standardizeFile: %q %v moved=%v", got, err, moved)
	}
	streams, _ := probeStreams(context.Background(), got)
	var codecs []string
	for _, s := range streams {
		if s.Type == "audio" {
			codecs = append(codecs, s.Codec)
		}
	}
	if strings.Join(codecs, ",") != "ac3,aac" {
		t.Fatalf("audio: %v", codecs)
	}
}

func TestStandardizeSidecars(t *testing.T) {
	needFF(t)
	dir := t.TempDir()
	vid := filepath.Join(dir, "Film (2020).mkv")
	os.WriteFile(vid, []byte("x"), 0o644)
	os.WriteFile(filepath.Join(dir, "Film (2020).en.srt"),
		[]byte("1\r\n00:00:01,000 --> 00:00:02,000\r\n<font color=\"red\">It\x92s \x93fine\x94</font>\r\n"), 0o644)
	os.WriteFile(filepath.Join(dir, "Film (2020).fr.ass"), []byte(testASS), 0o644)
	os.WriteFile(filepath.Join(dir, "Other.en.srt"), []byte("1\r\n"), 0o644)

	n, err := standardizeSidecars(context.Background(), vid)
	if err != nil || n != 2 {
		t.Fatalf("changed %d, %v", n, err)
	}
	b, _ := os.ReadFile(filepath.Join(dir, "Film (2020).en.srt"))
	if string(b) != "1\n00:00:01,000 --> 00:00:02,000\nIt’s “fine”\n" {
		t.Fatalf("srt: %q", b)
	}
	b, err = os.ReadFile(filepath.Join(dir, "Film (2020).fr.srt"))
	if err != nil || !strings.Contains(string(b), "<i>Hello</i> there") || !strings.Contains(string(b), "-->") {
		t.Fatalf("ass -> srt: %q %v", b, err)
	}
	if exists(filepath.Join(dir, "Film (2020).fr.ass")) {
		t.Fatal("the .ass is still there")
	}
	if b, _ := os.ReadFile(filepath.Join(dir, "Other.en.srt")); string(b) != "1\r\n" {
		t.Fatal("touched another video's subtitles")
	}
	if n, _ := standardizeSidecars(context.Background(), vid); n != 0 {
		t.Fatalf("second run changed %d", n)
	}
}

// A Dolby Vision file whose new copy lost DV must be kept as it was.
func TestStandardizeKeepsOriginalWhenDVLost(t *testing.T) {
	oldM := Media
	Media = t.TempDir()
	defer func() { Media = oldM }()
	bin := t.TempDir()
	write := func(name, script string) {
		if err := os.WriteFile(filepath.Join(bin, name), []byte("#!/bin/sh\n"+script), 0o755); err != nil {
			t.Fatal(err)
		}
	}
	// every output file ffmpeg/mkvmerge is asked for gets written
	write("ffmpeg", `for a in "$@"; do case "$a" in */.standardize/*) printf x > "$a" ;; esac; done
echo "out_time_us=1000000" >&2
`)
	write("mkvmerge", `case "$1" in -J) echo '{"tracks":[{"id":0,"type":"video"},{"id":1,"type":"audio"}]}'; exit 0 ;; esac
while [ $# -gt 0 ]; do if [ "$1" = "-o" ]; then printf x > "$2"; shift 2; continue; fi; shift; done
`)
	write("ffprobe", `args="$*"
last=""
for a in "$@"; do last="$a"; done
case "$last" in
  */.standardize/new.*) dv=0; streams='{"streams":[{"index":0,"codec_type":"video","codec_name":"hevc"},{"index":1,"codec_type":"audio","codec_name":"truehd"},{"index":2,"codec_type":"audio","codec_name":"aac"}]}' ;;
  *) dv=8; streams='{"streams":[{"index":0,"codec_type":"video","codec_name":"hevc"},{"index":1,"codec_type":"audio","codec_name":"truehd"}]}' ;;
esac
case "$args" in
  *format=duration*) echo 10.0 ;;
  *dv_profile*) echo $dv ;;
  *json*) printf '%s\n' "$streams" ;;
esac
`)
	t.Setenv("PATH", bin+":"+os.Getenv("PATH"))

	dir := filepath.Join(Media, "Movies", "DV (2020)")
	os.MkdirAll(dir, 0o755)
	orig := filepath.Join(dir, "DV (2020).mkv")
	os.WriteFile(orig, []byte("original-dv8"), 0o644)

	got, err := standardizeFile(context.Background(), stdTestEngine(t, "dvstd"), orig, nil)
	if err == nil || !strings.Contains(err.Error(), "Dolby Vision") || got != orig {
		t.Fatalf("want a Dolby Vision error, got %q %v", got, err)
	}
	if b, _ := os.ReadFile(orig); string(b) != "original-dv8" {
		t.Fatalf("original changed: %q", b)
	}
	if exists(filepath.Join(dir, ".standardize")) {
		t.Fatal("work folder left behind")
	}
}

func TestStandardizeDVUsesSinglePassFFmpegWhenPreserved(t *testing.T) {
	oldM := Media
	Media = t.TempDir()
	defer func() { Media = oldM }()
	bin := t.TempDir()
	write := func(name, script string) {
		if err := os.WriteFile(filepath.Join(bin, name), []byte("#!/bin/sh\n"+script), 0o755); err != nil {
			t.Fatal(err)
		}
	}
	write("ffmpeg", `for a in "$@"; do case "$a" in */.standardize/*) printf 'new-dv8' > "$a" ;; esac; done
echo "out_time_us=1000000" >&2
`)
	write("mkvmerge", `echo "mkvmerge should not run" >&2
exit 1
`)
	write("ffprobe", `args="$*"
last=""
for a in "$@"; do last="$a"; done
case "$last" in
  */.standardize/new.*) streams='{"streams":[{"index":0,"codec_type":"video","codec_name":"hevc"},{"index":1,"codec_type":"audio","codec_name":"truehd"},{"index":2,"codec_type":"audio","codec_name":"aac"}]}' ;;
  *) streams='{"streams":[{"index":0,"codec_type":"video","codec_name":"hevc"},{"index":1,"codec_type":"audio","codec_name":"truehd"}]}' ;;
esac
case "$args" in
  *format=duration*) echo 10.0 ;;
  *dv_profile*) echo 8 ;;
  *json*) printf '%s\n' "$streams" ;;
esac
`)
	t.Setenv("PATH", bin+":"+os.Getenv("PATH"))

	dir := filepath.Join(Media, "Movies", "DV (2020)")
	os.MkdirAll(dir, 0o755)
	orig := filepath.Join(dir, "DV (2020).mkv")
	os.WriteFile(orig, []byte("original-dv8"), 0o644)

	got, err := standardizeFile(context.Background(), stdTestEngine(t, "dv1pass"), orig, nil)
	if err != nil || got != orig {
		t.Fatalf("standardizeFile failed: %q %v", got, err)
	}
	if b, _ := os.ReadFile(orig); string(b) != "new-dv8" {
		t.Fatalf("expected single-pass output, got %q", b)
	}
}

func TestStandardizeNeedsFreeSpace(t *testing.T) {
	needFF(t)
	old := stdFree
	stdFree = func(string) int64 { return 0 }
	defer func() { stdFree = old }()
	dir := t.TempDir()
	src := filepath.Join(dir, "F (2020).mkv")
	makeClip(t, src, "1", "-c:a", "ac3")
	before, _ := os.ReadFile(src)
	if _, err := standardizeFile(context.Background(), stdTestEngine(t, "free"), src, nil); err == nil || !strings.Contains(err.Error(), "free space") {
		t.Fatalf("want a free space error, got %v", err)
	}
	if after, _ := os.ReadFile(src); string(after) != string(before) {
		t.Fatal("original changed")
	}
}

// The Dolby Vision path (mkvmerge) on a real file: the test clip has no DV,
// so stdMkvmerge is called directly.
func TestStdMkvmergeRealTools(t *testing.T) {
	needFF(t)
	if _, err := exec.LookPath("mkvmerge"); err != nil {
		t.Skip("no mkvmerge")
	}
	dir := t.TempDir()
	ass := filepath.Join(dir, "in.ass")
	os.WriteFile(ass, []byte(testASS), 0o644)
	src := filepath.Join(dir, "src.mkv")
	ffrun(t, "-f", "lavfi", "-i", "testsrc2=size=320x180:rate=24", "-f", "lavfi", "-i", "sine=frequency=440", "-i", ass, "-t", "3",
		"-map", "0:v", "-map", "1:a", "-map", "2:s", "-c:v", "libx264", "-preset", "ultrafast", "-pix_fmt", "yuv420p",
		"-c:a", "ac3", "-ac", "6", "-c:s", "ass", "-metadata:s:a:0", "language=eng", "-metadata:s:s:0", "language=fra",
		"-disposition:s:0", "forced", src)
	ctx := context.Background()
	streams, err := probeStreams(ctx, src)
	if err != nil {
		t.Fatal(err)
	}
	sp, _ := planStandardize(streams, "mkv", nil)
	work := filepath.Join(dir, ".standardize")
	os.MkdirAll(work, 0o755)
	out := filepath.Join(work, "new.mkv")
	if err := stdMkvmerge(ctx, stdTestEngine(t, "mkv"), src, out, streams, sp, duration(ctx, src), work); err != nil {
		t.Fatal(err)
	}
	got, err := probeStreams(ctx, out)
	if err != nil {
		t.Fatal(err)
	}
	var kinds []string
	for _, s := range got {
		kinds = append(kinds, s.Type+":"+s.Codec)
	}
	if strings.Join(kinds, ",") != "video:h264,audio:ac3,audio:aac,subtitle:subrip" {
		t.Fatalf("tracks: %v", kinds)
	}
	if a := got[2]; a.Tags.Title != stdAACTitle || a.Tags.Language != "eng" || a.Disp.Default != 0 || a.Channels != 2 {
		t.Fatalf("aac copy: %+v", a)
	}
	if s := got[3]; s.Tags.Language != "fre" && s.Tags.Language != "fra" || s.Disp.Forced != 1 {
		t.Fatalf("subtitle: %+v", s)
	}
}

func TestPlanPathsStandardize(t *testing.T) {
	old := Media
	Media = "/lib"
	defer func() { Media = old }()
	dir, fn, final, err := planPaths(Plan{Kind: "movie", Title: "Whatever", Standardize: true, Into: "Movies/loose name.mkv"})
	if err != nil || dir != "/lib/Movies" || fn != "loose name.mkv" || final != "/lib/Movies/loose name.mkv" {
		t.Fatalf("%q %q %q %v", dir, fn, final, err)
	}
	if _, _, final, _ := planPaths(Plan{Standardize: true, Into: "../../etc/x.mkv"}); final != "/lib/etc/x.mkv" {
		t.Fatalf("escaped the library: %q", final)
	}
	if _, _, _, err := planPaths(Plan{Standardize: true}); err == nil {
		t.Fatal("standardize without a file")
	}
	if pv := preview(Plan{Kind: "tv", Standardize: true, Into: "TV Shows/S/Season 01/s01e02.mkv"}); pv.Dest != "TV Shows/S/Season 01/s01e02.mkv" {
		t.Fatalf("dest %q", pv.Dest)
	}
}

func TestNeedsStd(t *testing.T) {
	for _, c := range []struct {
		codecs []string
		want   bool
	}{{[]string{"truehd"}, true}, {[]string{"eac3", "aac"}, false}, {nil, false}} {
		it := &Item{ID: "x", Type: "movie", Info: &MInfo{VCodec: "H.264", ACodecs: c.codecs}}
		if got := fileOf(it, map[string]bool{}, Caps{}).NeedsStd; got != c.want {
			t.Errorf("%v: needs_std %v", c.codecs, got)
		}
	}
}

// stdServer: a server whose library holds one film, an AC-3 MKV with an ASS subtitle.
func stdServer(t *testing.T) (*Server, http.Handler, string) {
	needFF(t)
	oldM, oldJ := Media, JobsDir
	Media, JobsDir = t.TempDir(), t.TempDir()
	t.Cleanup(func() { Media, JobsDir = oldM, oldJ })
	dir := filepath.Join(Media, "Movies", "Film (2020)")
	os.MkdirAll(dir, 0o755)
	ass := filepath.Join(t.TempDir(), "in.ass")
	os.WriteFile(ass, []byte(testASS), 0o644)
	src := filepath.Join(dir, "Film (2020).mkv")
	ffrun(t, "-f", "lavfi", "-i", "testsrc2=size=320x180:rate=24", "-f", "lavfi", "-i", "sine=frequency=440", "-i", ass, "-t", "3",
		"-map", "0:v", "-map", "1:a", "-map", "2:s", "-c:v", "libx264", "-preset", "ultrafast", "-pix_fmt", "yuv420p",
		"-c:a", "ac3", "-ac", "6", "-c:s", "ass", "-metadata:s:a:0", "language=eng", "-metadata:s:s:0", "language=eng", src)
	srv, _ := testServer(t, defaultAriaOK)
	it := &Item{ID: "m1", Type: "movie", Title: "Film", Year: 2020, file: src, Size: size(src)}
	srv.p.c = &Catalog{items: map[string]*Item{"m1": it}}
	srv.p.w = newTestWatch()
	return srv, srv.routes(), src
}

func call(t *testing.T, h http.Handler, method, path, body string) (int, map[string]any) {
	t.Helper()
	req := httptest.NewRequest(method, path, strings.NewReader(body))
	req.Header.Set("Content-Type", "application/json")
	rec := httptest.NewRecorder()
	h.ServeHTTP(rec, req)
	var out map[string]any
	json.Unmarshal(rec.Body.Bytes(), &out)
	return rec.Code, out
}

func waitJob(t *testing.T, e *Engine, id string) Job {
	t.Helper()
	deadline := time.Now().Add(60 * time.Second)
	for time.Now().Before(deadline) {
		if j, ok := e.store.Get(id); ok && !j.busy() {
			return j
		}
		time.Sleep(50 * time.Millisecond)
	}
	t.Fatal("job didn't finish")
	return Job{}
}

func TestManagerTracks(t *testing.T) {
	_, h, _ := stdServer(t)
	code, r := call(t, h, "GET", "/api/manager/tracks/m1", "")
	if code != 200 {
		t.Fatalf("%d %v", code, r)
	}
	streams, _ := r["streams"].([]any)
	if len(streams) != 2 {
		t.Fatalf("streams: %v", r["streams"])
	}
	a, s := streams[0].(map[string]any), streams[1].(map[string]any)
	if a["type"] != "audio" || a["codec"] != "ac3" || a["lang_name"] != "English" || s["type"] != "subtitle" || s["codec"] != "ass" {
		t.Fatalf("tracks: %v %v", a, s)
	}
	if r["needs_standardize"] != true || !strings.Contains(r["summary"].(string), "Stereo (AAC)") {
		t.Fatalf("plan: %v %v", r["needs_standardize"], r["summary"])
	}
	if code, _ := call(t, h, "GET", "/api/manager/tracks/nope", ""); code != 404 {
		t.Fatalf("missing title: %d", code)
	}
}

func TestManagerStandardize(t *testing.T) {
	srv, h, src := stdServer(t)
	e := srv.e

	// no sound at all is refused
	if code, r := call(t, h, "POST", "/api/manager/standardize", `{"id":"m1","tracks":{"manual":true,"audio":[],"subs":[2]}}`); code != 400 || !strings.Contains(fmt.Sprint(r["error"]), "audio") {
		t.Fatalf("0 audio tracks: %d %v", code, r)
	}
	// a job already working on the file
	e.store.Add(&Job{ID: "busy1", State: Processing, Files: []string{src}, Plan: Plan{Kind: "movie", Title: "Film", Year: "2020"}, Log: []string{}})
	if code, r := call(t, h, "POST", "/api/manager/standardize", `{"id":"m1"}`); code != 400 || !strings.Contains(fmt.Sprint(r["error"]), "working") {
		t.Fatalf("busy: %d %v", code, r)
	}
	e.store.Remove("busy1")

	code, r := call(t, h, "POST", "/api/manager/standardize", `{"id":"m1"}`)
	if code != 200 || r["dest"] != "Movies/Film (2020)/Film (2020).mkv" || r["plan"].(map[string]any)["standardize"] != true {
		t.Fatalf("queue: %d %v", code, r)
	}
	id := r["id"].(string)
	if !srv.busyFiles()[src] {
		t.Error("the library file isn't marked busy while it's worked on")
	}
	j := waitJob(t, e, id)
	if j.State != Done {
		t.Fatalf("job: %s %v", j.State, j.Log)
	}
	streams, err := probeStreams(context.Background(), src)
	if err != nil {
		t.Fatal(err)
	}
	var codecs []string
	for _, s := range streams {
		codecs = append(codecs, s.Codec)
	}
	if strings.Join(codecs, ",") != "h264,ac3,aac,subrip" {
		t.Fatalf("streams after: %v", codecs)
	}

	// retry when the file is gone says so, and never turns into a download
	gone := filepath.Join(filepath.Dir(src), "gone.mkv")
	e.store.Add(&Job{ID: "gone1", State: Failed, Files: []string{gone}, Downloaded: true, Placed: true, Log: []string{},
		Plan: Plan{Kind: "movie", Standardize: true, Into: rel(gone)}})
	if _, err := e.Action("gone1", "retry", "", false); err == nil || !strings.Contains(err.Error(), "no longer in the library") {
		t.Fatalf("retry of a missing file: %v", err)
	}
	if j, _ := e.store.Get("gone1"); j.State != Failed || j.URL != "" {
		t.Fatalf("retry changed the job: %+v", j)
	}

	// cancel with delete never deletes the library file
	e.store.Add(&Job{ID: "cx1", State: Processing, Files: []string{src}, Downloaded: true, Placed: true, Log: []string{},
		Plan: Plan{Kind: "movie", Standardize: true, Into: rel(src)}})
	if _, err := e.Action("cx1", "cancel", "", true); err != nil {
		t.Fatal(err)
	}
	e.cancelDelete("cx1") // waits for the delete step
	if !exists(src) {
		t.Fatal("cancel deleted the library file")
	}
}

func TestPostJobsKeepsTracks(t *testing.T) {
	oldM, oldJ := Media, JobsDir
	Media, JobsDir = t.TempDir(), t.TempDir()
	defer func() { Media, JobsDir = oldM, oldJ }()
	srv, _ := testServer(t, defaultAriaOK)
	body := `{"probe":{"url":"http://example.com/f.mkv","filename":"F.2020.mkv","connections":1},
		"plan":{"kind":"movie","title":"F","year":"2020","ext":"mkv","tracks":{"manual":true,"audio":[1],"subs":[3,4]}}}`
	code, r := call(t, srv.routes(), "POST", "/api/jobs", body)
	if code != 200 {
		t.Fatalf("%d %v", code, r)
	}
	j, _ := srv.e.store.Get(r["id"].(string))
	if tp := j.Plan.Tracks; tp == nil || !tp.Manual || fmt.Sprint(tp.Audio) != "[1]" || fmt.Sprint(tp.Subs) != "[3 4]" {
		t.Fatalf("tracks: %+v", j.Plan.Tracks)
	}
	// a download can't pose as a standardize job
	if code, _ := call(t, srv.routes(), "POST", "/api/jobs", strings.Replace(body, `"ext":"mkv"`, `"ext":"mkv","standardize":true,"into":"Movies/x.mkv"`, 1)); code != 400 {
		t.Fatalf("standardize download: %d", code)
	}
}

func TestDTSCoreOnlyFlag(t *testing.T) {
	mkPlan := func(codec, profile string) stdPlan {
		s := pst(1, "audio", codec, "eng", 6, 1, "")
		s.Profile = profile
		sp, err := planStandardize([]probeStream{video0(), s}, "mkv", nil)
		if err != nil {
			t.Fatal(err)
		}
		return sp
	}

	dtsHD := mkPlan("dts", "DTS-HD MA")
	if !dtsCoreOnly(dtsHD) {
		t.Fatal("dtsCoreOnly(DTS-HD MA) = false, want true")
	}
	args := stdFFmpegArgs("in.mkv", "out.mkv", dtsHD)
	if len(args) < 4 || args[0] != "-core_only" || args[1] != "1" || args[2] != "-i" || args[3] != "in.mkv" {
		t.Fatalf("DTS-HD MA args prefix = %v, want [-core_only 1 -i in.mkv ...]", args[:min(4, len(args))])
	}
	joined := " " + strings.Join(args, " ") + " "
	for _, want := range []string{" -aac_coder:a:1 fast ", " -b:a:1 192k "} {
		if !strings.Contains(joined, want) {
			t.Fatalf("args %v missing %q", args, strings.TrimSpace(want))
		}
	}

	for _, tc := range []struct {
		name, codec, profile string
	}{
		{"DTS Express", "dts", "DTS Express"},
		{"AC-3", "ac3", ""},
		{"TrueHD", "truehd", "Dolby TrueHD + Dolby Atmos"},
	} {
		sp := mkPlan(tc.codec, tc.profile)
		if dtsCoreOnly(sp) {
			t.Fatalf("%s: dtsCoreOnly = true, want false", tc.name)
		}
		for _, a := range stdFFmpegArgs("in.mkv", "out.mkv", sp) {
			if a == "-core_only" {
				t.Fatalf("%s: unexpected -core_only in args %v", tc.name, stdFFmpegArgs("in.mkv", "out.mkv", sp))
			}
		}
	}
}

func TestParseFFProbeDur(t *testing.T) {
	cases := []struct {
		in   string
		want float64
	}{
		{"", 0},
		{"N/A", 0},
		{"10.5", 10.5},
		{"02:52:35.721000000", 2*3600 + 52*60 + 35.721},
		{"00:01:02.5", 62.5},
		{"bad", 0},
	}
	for _, tc := range cases {
		got := parseFFProbeDur(tc.in)
		if got < tc.want-0.001 || got > tc.want+0.001 {
			t.Errorf("parseFFProbeDur(%q) = %v, want %v", tc.in, got, tc.want)
		}
	}
}

func TestVerifyStdDuration(t *testing.T) {
	vSrc := video0()
	vSrc.Tags.Duration = "02:52:35.721000000" // 10355.721s
	eng := pst(1, "audio", "dts", "eng", 6, 1, "")
	eng.Tags.Duration = "02:52:35.680000000" // 10355.68s
	hin := pst(2, "audio", "eac3", "hin", 6, 0, "")
	hin.Tags.Duration = "02:56:46.944000000" // 10606.944s (longer dropped dub)

	srcStreams := []probeStream{vSrc, eng, hin}
	sp, err := planStandardize(srcStreams, "mkv", &TrackPlan{Manual: true, Audio: []int{1}})
	if err != nil {
		t.Fatal(err)
	}

	// Output has video + kept eng duration (~10355.7s), container format duration also 10355.7s
	vOut := video0()
	vOut.Tags.Duration = "02:52:35.721000000"
	if err := verifyStdDuration(srcStreams, sp, 10606.944, []probeStream{vOut}, 10355.721); err != nil {
		t.Fatalf("dropped longer dub failed with outVDur: %v", err)
	}

	// Same when output stream has no per-stream duration (uses kept max = 10355.721)
	if err := verifyStdDuration(srcStreams, sp, 10606.944, []probeStream{video0()}, 10355.721); err != nil {
		t.Fatalf("dropped longer dub failed without outVDur: %v", err)
	}

	// Truncated output video fails
	vShort := video0()
	vShort.Duration = "10200.0"
	if err := verifyStdDuration(srcStreams, sp, 10606.944, []probeStream{vShort}, 10200.0); err == nil {
		t.Fatal("truncated output video passed verification")
	}

	// Missing per-stream durations falls back to format duration
	plainSrc := []probeStream{video0(), pst(1, "audio", "ac3", "eng", 6, 1, "")}
	plainPlan, _ := planStandardize(plainSrc, "mkv", nil)
	if err := verifyStdDuration(plainSrc, plainPlan, 10.0, []probeStream{video0()}, 10.0); err != nil {
		t.Fatalf("format duration fallback failed: %v", err)
	}
	if err := verifyStdDuration(plainSrc, plainPlan, 10.0, []probeStream{video0()}, 8.0); err == nil {
		t.Fatal("format duration mismatch passed verification")
	}
}

func TestStandardizeDropsLongerDubTrack(t *testing.T) {
	needFF(t)
	dir := t.TempDir()
	src := filepath.Join(dir, "LongDub (2026).mkv")
	ffrun(t, "-f", "lavfi", "-i", "testsrc2=size=320x180:rate=24:duration=3",
		"-f", "lavfi", "-i", "sine=frequency=440:duration=3",
		"-f", "lavfi", "-i", "sine=frequency=880:duration=6",
		"-map", "0:v", "-map", "1:a", "-map", "2:a",
		"-c:v", "libx264", "-preset", "ultrafast", "-pix_fmt", "yuv420p",
		"-c:a", "ac3", "-ac", "2",
		"-metadata:s:a:0", "language=eng", "-metadata:s:a:1", "language=hin",
		src)

	ctx := context.Background()
	if d := duration(ctx, src); d < 5.0 {
		t.Fatalf("expected source container duration >= 5s due to longer dub, got %.2f", d)
	}
	streams, err := probeStreams(ctx, src)
	if err != nil {
		t.Fatal(err)
	}
	engIdx := -1
	for _, s := range streams {
		if s.Type == "audio" && s.Tags.Language == "eng" {
			engIdx = s.Index
		}
	}
	if engIdx < 0 {
		t.Fatalf("missing eng track in %+v", streams)
	}

	got, err := standardizeFile(ctx, stdTestEngine(t, "longdub"), src, &TrackPlan{Manual: true, Audio: []int{engIdx}})
	if err != nil {
		t.Fatalf("standardizeFile failed: %v", err)
	}
	if d := duration(ctx, got); d < 2.5 || d > 4.0 {
		t.Fatalf("unexpected output duration %.2f (want ~3s)", d)
	}
	outStreams, err := probeStreams(ctx, got)
	if err != nil {
		t.Fatal(err)
	}
	var codecs []string
	for _, s := range outStreams {
		codecs = append(codecs, s.Codec)
	}
	if strings.Join(codecs, ",") != "h264,ac3,aac" {
		t.Fatalf("streams after: %v", codecs)
	}
}
