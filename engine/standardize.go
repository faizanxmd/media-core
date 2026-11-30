package main

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"log"
	"math"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"slices"
	"strconv"
	"strings"
	"time"
	"unicode/utf16"
	"unicode/utf8"
)

// Standardizing a file after it lands: the picture is never touched (copied,
// never re-encoded), every sound track stays as it came, and a Stereo AAC copy
// is added beside the ones phones and browsers can't play, so every device has
// a track that plays. Text subtitles become clean UTF-8 SRT (MP4: mov_text);
// picture subtitles (PGS, VobSub) are kept as they are.

// stdNeedBytes is the free space standardizing a file of src bytes needs: a
// whole new copy, plus room for the added tracks.
func stdNeedBytes(src int64) int64 { return src + min(max(src/10, 50<<20), 1<<30) }

// stdWork is a plan's work in bytes of plain copying: each Stereo AAC copy
// decodes and encodes a track, costing about half as much again.
func stdWork(sp stdPlan, src int64) float64 {
	if !sp.Needed {
		return 0
	}
	return float64(src) * (1 + 0.5*float64(len(sp.AACSources)))
}

// estimateStdSec guesses how long standardizing takes at bps (Settings.stdBps):
// nothing when already standard, else at least a few seconds.
func estimateStdSec(sp stdPlan, src int64, bps float64) int64 {
	w := stdWork(sp, src)
	if w == 0 || bps <= 0 {
		return 0
	}
	return max(int64(w/bps+0.5), 5)
}

// stdPlanFromInfos plans standardizing a link from the tracks its probe read,
// before it downloads (every track kept).
func stdPlanFromInfos(infos []StreamInfo, container string) (stdPlan, error) {
	streams := []probeStream{{Index: 1 << 20, Type: "video", Codec: "h264"}}
	for _, in := range infos {
		s := probeStream{Index: in.Index, Type: in.Type, Codec: in.Codec, Channels: in.Channels}
		s.Tags.Language, s.Tags.Title = in.Lang, in.Title
		if in.Default {
			s.Disp.Default = 1
		}
		if in.Forced {
			s.Disp.Forced = 1
		}
		streams = append(streams, s)
	}
	return planStandardize(streams, container, nil)
}

// stdFree is the free space where a file's new copy is written (a test can fake it).
var stdFree = func(dir string) int64 { f, _ := diskAt(dir); return f }

// ---------- languages ----------

var langCodes = map[string]string{
	"en": "eng", "hi": "hin", "fr": "fra", "fre": "fra", "de": "deu", "ger": "deu", "zh": "zho", "chi": "zho",
	"nl": "nld", "dut": "nld", "ta": "tam", "te": "tel", "ml": "mal", "ko": "kor", "ja": "jpn", "es": "spa",
	"it": "ita", "pt": "por", "ru": "rus", "ar": "ara", "ur": "urd", "bn": "ben", "pa": "pan", "kn": "kan",
	"mr": "mar", "gu": "guj", "sv": "swe", "da": "dan", "no": "nor", "nb": "nob", "fi": "fin", "pl": "pol",
	"tr": "tur", "th": "tha", "cs": "ces", "cze": "ces", "el": "ell", "gre": "ell", "he": "heb", "id": "ind",
	"ms": "msa", "may": "msa", "vi": "vie", "hu": "hun", "ro": "ron", "rum": "ron", "uk": "ukr", "fa": "fas",
	"per": "fas",
}

// normLang turns "en", "eng", "en-US" into one code ("eng"), so tracks in the
// same language match whatever the file calls them. "" for none or "und".
func normLang(code string) string {
	c := strings.ToLower(strings.TrimSpace(code))
	if i := strings.IndexAny(c, "-_"); i >= 0 {
		c = c[:i]
	}
	if c == "und" || c == "" {
		return ""
	}
	if n := langCodes[c]; n != "" {
		return n
	}
	return c
}

// ---------- subtitle text ----------

var cp1252 = [32]rune{
	0x20AC, 0x81, 0x201A, 0x0192, 0x201E, 0x2026, 0x2020, 0x2021, 0x02C6, 0x2030, 0x0160, 0x2039, 0x0152, 0x8D, 0x017D, 0x8F,
	0x90, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013, 0x2014, 0x02DC, 0x2122, 0x0161, 0x203A, 0x0153, 0x9D, 0x017E, 0x0178,
}

// decodeSubBytes reads a subtitle file in whatever text encoding it came in:
// UTF-8 (BOM dropped), UTF-16 with a BOM, else Windows-1252.
func decodeSubBytes(b []byte) string {
	switch {
	case bytes.HasPrefix(b, []byte{0xEF, 0xBB, 0xBF}):
		b = b[3:]
	case len(b) >= 2 && (b[0] == 0xFF && b[1] == 0xFE || b[0] == 0xFE && b[1] == 0xFF):
		le := b[0] == 0xFF
		u := make([]uint16, 0, len(b)/2)
		for i := 2; i+1 < len(b); i += 2 {
			if le {
				u = append(u, uint16(b[i])|uint16(b[i+1])<<8)
			} else {
				u = append(u, uint16(b[i])<<8|uint16(b[i+1]))
			}
		}
		return string(utf16.Decode(u))
	}
	if utf8.Valid(b) {
		return string(b)
	}
	var s strings.Builder
	s.Grow(len(b) + len(b)/8)
	for _, c := range b {
		switch {
		case c >= 0x80 && c <= 0x9F:
			s.WriteRune(cp1252[c-0x80])
		default:
			s.WriteRune(rune(c)) // 0x00-0x7F and 0xA0-0xFF are Latin-1
		}
	}
	return s.String()
}

var (
	reFont     = regexp.MustCompile(`(?i)</?font[^>]*>`)
	reOverride = regexp.MustCompile(`\{\\[^}]*\}`)
)

// cleanSRTText makes an SRT's text uniform: \n line ends, ASS italics as
// <i>…</i>, colour/font tags and other ASS override codes ({\an8}) gone. Cue
// numbers and times are left as they are.
func cleanSRTText(s string) string {
	s = strings.ReplaceAll(s, "\r\n", "\n")
	s = strings.ReplaceAll(s, "\r", "\n")
	s = reOverride.ReplaceAllStringFunc(s, func(o string) string {
		switch {
		case strings.Contains(o, `\i1`):
			return "<i>"
		case strings.Contains(o, `\i0`):
			return "</i>"
		}
		return ""
	})
	s = reFont.ReplaceAllString(s, "")
	if s != "" && !strings.HasSuffix(s, "\n") {
		s += "\n"
	}
	return s
}

// writeAtomic writes b beside p and renames it into place.
func writeAtomic(p string, b []byte) error {
	tmp := filepath.Join(filepath.Dir(p), "."+filepath.Base(p)+".tmp")
	if err := os.WriteFile(tmp, b, 0o664); err != nil {
		os.Remove(tmp)
		return err
	}
	if err := os.Rename(tmp, p); err != nil {
		os.Remove(tmp)
		return err
	}
	return nil
}

var sidecarText = set("srt", "ass", "ssa", "vtt")

// standardizeSidecars makes the text subtitles beside a video clean UTF-8 SRT:
// an .srt is rewritten in place (only if that changes it); an .ass, .ssa or
// .vtt is turned into an .srt of the same name and removed. One that can't be
// converted is left as it is.
func standardizeSidecars(ctx context.Context, videoPath string) (changed int, err error) {
	dir, base := filepath.Dir(videoPath), baseName(videoPath)+"."
	ents, err := os.ReadDir(dir)
	if err != nil {
		return 0, err
	}
	work := filepath.Join(dir, ".standardize-subs")
	defer os.RemoveAll(work)
	for _, e := range ents {
		name := e.Name()
		x := ext(name)
		if e.IsDir() || !strings.HasPrefix(name, base) || !sidecarText[x] {
			continue
		}
		if ctx.Err() != nil {
			return changed, ctx.Err()
		}
		p := filepath.Join(dir, name)
		b, err := os.ReadFile(p)
		if err != nil {
			continue
		}
		text := decodeSubBytes(b)
		if x == "srt" {
			if out := cleanSRTText(text); out != string(b) {
				if err := writeAtomic(p, []byte(out)); err != nil {
					log.Printf("subtitles: can't rewrite %s: %v", name, err)
					continue
				}
				changed++
			}
			continue
		}
		srt, err := convertSubText(ctx, work, x, text)
		if err != nil || strings.TrimSpace(srt) == "" {
			log.Printf("subtitles: kept %s as it is: can't make it SRT (%v)", name, err)
			continue
		}
		dst := uniqueSubPath(strings.TrimSuffix(p, filepath.Ext(p)) + ".srt")
		if err := writeAtomic(dst, []byte(srt)); err != nil {
			log.Printf("subtitles: can't write %s: %v", filepath.Base(dst), err)
			continue
		}
		os.Remove(p)
		changed++
	}
	return changed, nil
}

// convertSubText turns ASS/SSA/WebVTT text into clean SRT with ffmpeg.
func convertSubText(ctx context.Context, work, x, text string) (string, error) {
	if err := os.MkdirAll(work, 0o2775); err != nil {
		return "", err
	}
	in, out := filepath.Join(work, "in."+x), filepath.Join(work, "out.srt")
	defer os.Remove(in)
	defer os.Remove(out)
	if err := os.WriteFile(in, []byte(text), 0o600); err != nil {
		return "", err
	}
	if b, err := exec.CommandContext(ctx, "ffmpeg", "-nostdin", "-loglevel", "error", "-y", "-i", in, "-c:s", "srt", out).CombinedOutput(); err != nil {
		return "", fmt.Errorf("%v: %s", err, last(strings.TrimSpace(string(b)), 200))
	}
	b, err := os.ReadFile(out)
	if err != nil {
		return "", err
	}
	return cleanSRTText(decodeSubBytes(b)), nil
}

// ---------- the plan ----------

type stdPlan struct {
	Needed     bool
	VIdx       int           // the picture's stream index
	KeptAudio  []probeStream // the file's own tracks, kept as they are
	KeptSubs   []probeStream
	SubCodec   []string      // per kept subtitle: "srt", "mov_text" or "copy"
	AACSources []probeStream // tracks a Stereo AAC copy is made from
	OutExt     string        // mkv | mp4
	Dropped    int           // tracks left out (by hand only)
	SubsFixed  int           // subtitles turned into SRT/mov_text
	Remux      bool          // the container changes
}

var (
	mp4Audio   = set("aac", "ac3", "eac3", "mp3", "alac", "opus")
	pictureSub = set("hdmv_pgs_subtitle", "dvd_subtitle", "dvb_subtitle")
)

// planStandardize decides what a file needs. Without a hand-made choice every
// track is kept; tp.Manual keeps exactly the stream indices it lists.
func planStandardize(streams []probeStream, container string, tp *TrackPlan) (stdPlan, error) {
	sp := stdPlan{VIdx: -1}
	for _, s := range streams {
		if s.Type == "video" && s.Disp.Pic == 0 && s.Codec != "mjpeg" && s.Codec != "png" {
			sp.VIdx = s.Index
			break
		}
	}
	if sp.VIdx < 0 {
		return stdPlan{}, nil
	}
	manual := tp != nil && tp.Manual
	hasAudio := false
	for _, s := range streams {
		switch s.Type {
		case "audio":
			hasAudio = true
			if !manual || slices.Contains(tp.Audio, s.Index) {
				sp.KeptAudio = append(sp.KeptAudio, s)
			} else {
				sp.Dropped++
			}
		case "subtitle":
			if !manual || slices.Contains(tp.Subs, s.Index) {
				sp.KeptSubs = append(sp.KeptSubs, s)
			} else {
				sp.Dropped++
			}
		}
	}
	if hasAudio && len(sp.KeptAudio) == 0 {
		return stdPlan{}, errors.New("select at least one audio track")
	}

	// Stereo AAC copies: one per language that has no AAC track yet.
	hasAAC := map[string]bool{}
	for _, a := range sp.KeptAudio {
		if a.Codec == "aac" && !isCommentary(a.Tags.Title) {
			hasAAC[normLang(a.Tags.Language)] = true
		}
	}
	var cands []probeStream
	byLang := map[string]int{}
	for _, a := range sp.KeptAudio {
		l := normLang(a.Tags.Language)
		if a.Codec == "aac" || isCommentary(a.Tags.Title) || hasAAC[l] {
			continue
		}
		j, ok := byLang[l]
		if !ok {
			byLang[l] = len(cands)
			cands = append(cands, a)
			continue
		}
		if b := cands[j]; a.Channels > b.Channels || a.Channels == b.Channels && a.Disp.Default == 1 && b.Disp.Default == 0 {
			cands[j] = a
		}
	}
	if len(cands) <= 2 {
		sp.AACSources = cands
	} else { // many dubs: one copy, of the track a player starts with
		main := sp.KeptAudio[mainAudio(sp.KeptAudio)]
		if j, ok := byLang[normLang(main.Tags.Language)]; ok && !isCommentary(main.Tags.Title) {
			sp.AACSources = []probeStream{cands[j]}
		} else {
			sp.AACSources = cands[:1]
		}
	}

	sp.OutExt = "mkv"
	if container == "mp4" || container == "m4v" {
		ok := true
		for _, a := range sp.KeptAudio {
			ok = ok && mp4Audio[a.Codec]
		}
		for _, s := range sp.KeptSubs {
			ok = ok && textSubs[s.Codec]
		}
		if ok {
			sp.OutExt = "mp4"
		}
	}
	for _, s := range sp.KeptSubs {
		c := "copy"
		switch {
		case textSubs[s.Codec] && sp.OutExt == "mkv" && s.Codec != "subrip":
			c = "srt"
		case textSubs[s.Codec] && sp.OutExt == "mp4" && s.Codec != "mov_text":
			c = "mov_text"
		}
		if c != "copy" {
			sp.SubsFixed++
		}
		sp.SubCodec = append(sp.SubCodec, c)
	}
	sp.Remux = sp.OutExt != container && !(container == "m4v" && sp.OutExt == "mp4")
	sp.Needed = sp.Dropped > 0 || len(sp.AACSources) > 0 || sp.SubsFixed > 0 || sp.Remux
	return sp, nil
}

// stdPlanSummary says in a line what standardizing does to a file.
func stdPlanSummary(sp stdPlan) string {
	if !sp.Needed {
		return "Already standard"
	}
	var parts []string
	if sp.Dropped > 0 {
		parts = append(parts, fmt.Sprintf("drops %d track%s", sp.Dropped, plural(sp.Dropped)))
	}
	switch n := len(sp.AACSources); {
	case n == 1:
		parts = append(parts, "adds Stereo (AAC) backup")
	case n > 1:
		parts = append(parts, fmt.Sprintf("adds %d Stereo (AAC) backups", n))
	}
	if sp.SubsFixed > 0 {
		parts = append(parts, fmt.Sprintf("normalizes %d subtitle%s", sp.SubsFixed, plural(sp.SubsFixed)))
	}
	if sp.Remux {
		parts = append(parts, "remuxes to "+strings.ToUpper(sp.OutExt))
	}
	s := strings.Join(parts, ", ")
	if i := strings.LastIndex(s, ", "); i >= 0 {
		s = s[:i] + " and " + s[i+2:]
	}
	return strings.ToUpper(s[:1]) + s[1:]
}

// ---------- doing it ----------

const stdAACTitle = "Stereo (AAC)"

var aacArgs = []string{"aac", "-aac_coder", "fast", "-ac", "2", "-ar", "48000", "-b:a", "192k"}

// standardizeFile standardizes one library video (see the top of this file) and
// returns its path, which changes when the container does. The original is
// replaced only after the new copy is checked; on any error it stays as it was.
func standardizeFile(ctx context.Context, c jobCtx, path string, tp *TrackPlan) (string, error) {
	if n, err := standardizeSidecars(ctx, path); err == nil && n > 0 {
		c.log(fmt.Sprintf("Subtitles: %d file%s made clean UTF-8 SRT", n, plural(n)))
	}
	streams, err := probeStreams(ctx, path)
	if err != nil {
		return path, err
	}
	container := containerName("", path)
	sp, err := planStandardize(streams, container, tp)
	if err != nil || !sp.Needed {
		return path, err
	}
	sctx, cancel := context.WithTimeout(ctx, convertTimeout)
	defer cancel()
	ctx = sctx
	origDV := dvProfile(ctx, path)
	srcDur := duration(ctx, path)
	progDur := srcDur
	for _, s := range streams {
		if s.Index == sp.VIdx {
			if d := streamDur(s); d > 0 {
				progDur = d
			}
			break
		}
	}

	srcSize := size(path)
	if need := stdNeedBytes(srcSize); stdFree(filepath.Dir(path)) < need {
		return path, fmt.Errorf("not enough free space to standardize %s (needs %.1f GB)", filepath.Base(path), float64(need)/1e9)
	}
	work := filepath.Join(filepath.Dir(path), ".standardize")
	os.RemoveAll(work)
	if err := os.MkdirAll(work, 0o2775); err != nil {
		return path, err
	}
	defer os.RemoveAll(work)

	summary := stdPlanSummary(sp)
	c.phase(Converting, "Standardizing audio and subtitles")
	c.log("Standardizing: " + summary)
	out := filepath.Join(work, "new."+sp.OutExt)
	began := time.Now()
	err = runFFmpeg(ctx, c, progDur, stdFFmpegArgs(path, out, sp))
	if err == nil && origDV > 0 && sp.OutExt == "mkv" && dvProfile(ctx, out) != origDV && toolPath("mkvmerge") != "" {
		c.log("Dolby Vision metadata not preserved by ffmpeg; remuxing with mkvmerge")
		os.Remove(out)
		err = stdMkvmerge(ctx, c, path, out, streams, sp, progDur, work)
	}
	if err != nil {
		if ctx.Err() != nil {
			return path, ctx.Err()
		}
		return path, err
	}
	learnStdSpeed(c, sp, srcSize, time.Since(began))

	outStreams, err := probeStreams(ctx, out)
	if err != nil {
		return path, fmt.Errorf("verify failed: %w; kept original", err)
	}
	if err := verifyStdDuration(streams, sp, srcDur, outStreams, duration(ctx, out)); err != nil {
		return path, err
	}
	var outVideo, outAudio, outSubs int
	for _, s := range outStreams {
		switch {
		case s.Type == "video" && s.Disp.Pic == 0:
			outVideo++
		case s.Type == "audio":
			outAudio++
		case s.Type == "subtitle":
			outSubs++
		}
	}
	if outVideo < 1 || outAudio != len(sp.KeptAudio)+len(sp.AACSources) || outSubs != len(sp.KeptSubs) {
		return path, fmt.Errorf("verify failed: new file has %d video, %d audio and %d subtitle tracks, expected 1, %d and %d; kept original",
			outVideo, outAudio, outSubs, len(sp.KeptAudio)+len(sp.AACSources), len(sp.KeptSubs))
	}
	if origDV > 0 {
		if p := dvProfile(ctx, out); p != origDV {
			msg := fmt.Sprintf("verify failed: new file reports Dolby Vision profile %d, original %d; kept original", p, origDV)
			if toolPath("mkvmerge") == "" {
				msg += " (keeping Dolby Vision in MKV needs mkvmerge: " + installHint("mkvmerge") + ")"
			}
			return path, errors.New(msg)
		}
	}

	final := strings.TrimSuffix(path, filepath.Ext(path)) + "." + sp.OutExt
	if container == "m4v" && sp.OutExt == "mp4" {
		final = path
	}
	if final != path && exists(final) {
		return path, fmt.Errorf("%s already exists; kept original", filepath.Base(final))
	}
	if ctx.Err() != nil {
		return path, ctx.Err()
	}
	if err := os.Rename(out, final); err != nil {
		return path, err
	}
	dropStream(path)
	if final != path {
		dropStream(final)
		os.Remove(path)
		if c.e != nil && c.e.onMoved != nil && !strings.Contains(rel(path), "/.") {
			c.e.onMoved(path, final)
		}
	}
	log.Printf("[%s] standardized %s", c.id, final)
	c.log("Standardized: " + summary)
	return final, nil
}

// learnStdSpeed folds one rewrite's speed into Settings.AvgStdBps, the way
// finished downloads teach AvgBps; small or quick files say too little.
func learnStdSpeed(c jobCtx, sp stdPlan, src int64, elapsed time.Duration) {
	if src <= 20e6 || elapsed.Seconds() <= 5 || c.e == nil || c.e.settings == nil {
		return
	}
	bps := stdWork(sp, src) / elapsed.Seconds()
	c.e.settings.update(func(st *Settings) {
		if st.AvgStdBps == 0 {
			st.AvgStdBps = bps
		} else {
			st.AvgStdBps = 0.6*st.AvgStdBps + 0.4*bps
		}
	})
}

// parseFFProbeDur parses ffprobe stream duration strings (seconds or HH:MM:SS[.fff]).
func parseFFProbeDur(s string) float64 {
	s = strings.TrimSpace(s)
	if s == "" || s == "N/A" {
		return 0
	}
	if v, err := strconv.ParseFloat(s, 64); err == nil && v > 0 {
		return v
	}
	parts := strings.Split(s, ":")
	if len(parts) != 3 {
		return 0
	}
	h, err1 := strconv.Atoi(parts[0])
	m, err2 := strconv.Atoi(parts[1])
	sec, err3 := strconv.ParseFloat(parts[2], 64)
	if err1 != nil || err2 != nil || err3 != nil || h < 0 || m < 0 || sec < 0 {
		return 0
	}
	return float64(h)*3600 + float64(m)*60 + sec
}

func streamDur(s probeStream) float64 {
	if d := parseFFProbeDur(s.Duration); d > 0 {
		return d
	}
	return parseFFProbeDur(s.Tags.Duration)
}

// verifyStdDuration checks that the remuxed file kept the full video without
// failing when a dropped dub track ran longer than the video itself.
func verifyStdDuration(srcStreams []probeStream, sp stdPlan, srcFormatDur float64, outStreams []probeStream, outFormatDur float64) error {
	var srcVDur, outVDur float64
	for _, s := range srcStreams {
		if s.Index == sp.VIdx {
			srcVDur = streamDur(s)
			break
		}
	}
	for _, s := range outStreams {
		if s.Type == "video" && s.Disp.Pic == 0 && s.Codec != "mjpeg" && s.Codec != "png" {
			outVDur = streamDur(s)
			break
		}
	}
	if srcVDur > 0 && outVDur > 0 {
		if math.Abs(outVDur-srcVDur) > 1.0 {
			return fmt.Errorf("verify failed: new video runs %.1f s, original %.1f s; kept original", outVDur, srcVDur)
		}
		return nil
	}
	want := srcFormatDur
	if srcVDur > 0 {
		allKnown := true
		best := srcVDur
		for _, a := range sp.KeptAudio {
			d := streamDur(a)
			if d <= 0 {
				allKnown = false
				break
			}
			if d > best {
				best = d
			}
		}
		if allKnown {
			want = best
		}
	}
	if want <= 0 || outFormatDur <= 0 || math.Abs(outFormatDur-want) > 1.0 {
		return fmt.Errorf("verify failed: new file runs %.1f s, expected %.1f s; kept original", outFormatDur, want)
	}
	return nil
}

// dtsCoreOnly: DTS-HD is a plain DTS track with a lossless layer on top.
// Decoding only the plain part is ~35% faster on a small CPU and has no
// effect on `-c:a copy` (it is a decoder-only option).
func dtsCoreOnly(sp stdPlan) bool {
	for _, s := range sp.AACSources {
		if s.Codec == "dts" && !strings.Contains(s.Profile, "Express") {
			return true
		}
	}
	return false
}

// stdFFmpegArgs: one ffmpeg pass that copies the picture and kept tracks,
// adds the Stereo AAC copies after them, and converts text subtitles.
func stdFFmpegArgs(path, out string, sp stdPlan) []string {
	var a []string
	if dtsCoreOnly(sp) {
		a = append(a, "-core_only", "1")
	}
	a = append(a, "-i", path, "-map", "0:"+strconv.Itoa(sp.VIdx), "-c:v", "copy")
	hasDefault := false
	for i, s := range sp.KeptAudio {
		a = append(a, "-map", "0:"+strconv.Itoa(s.Index), "-c:a:"+strconv.Itoa(i), "copy")
		hasDefault = hasDefault || s.Disp.Default == 1
	}
	if len(sp.KeptAudio) > 0 && !hasDefault {
		// ffmpeg marks the first track default only when no disposition is set, and the copies set one
		a = append(a, "-disposition:a:"+strconv.Itoa(mainAudio(sp.KeptAudio)), "default")
	}
	for j, s := range sp.AACSources {
		n := strconv.Itoa(len(sp.KeptAudio) + j)
		a = append(a, "-map", "0:"+strconv.Itoa(s.Index), "-c:a:"+n, aacArgs[0], "-aac_coder:a:"+n, "fast", "-ac:a:"+n, "2", "-ar:a:"+n, "48000", "-b:a:"+n, "192k",
			"-metadata:s:a:"+n, "title="+stdAACTitle, "-disposition:a:"+n, "0")
		if sp.OutExt == "mp4" { // where an MP4 keeps a track's name
			a = append(a, "-metadata:s:a:"+n, "handler_name="+stdAACTitle)
		}
		if l := s.Tags.Language; l != "" {
			a = append(a, "-metadata:s:a:"+n, "language="+l)
		}
	}
	for k, s := range sp.KeptSubs {
		a = append(a, "-map", "0:"+strconv.Itoa(s.Index), "-c:s:"+strconv.Itoa(k), sp.SubCodec[k])
	}
	a = append(a, "-map_chapters", "0", "-max_muxing_queue_size", "4096")
	if sp.OutExt == "mp4" {
		a = append(a, "-movflags", "+faststart")
	}
	return append(a, "-y", out)
}

// runFFmpeg runs ffmpeg at low priority, showing its progress on the job.
func runFFmpeg(ctx context.Context, c jobCtx, srcDur float64, args []string) error {
	ff := lowPrio(ctx, "ffmpeg", append([]string{"-nostdin", "-loglevel", "error", "-nostats", "-progress", "pipe:2"}, args...)...)
	errPipe, err := ff.StderrPipe()
	if err != nil {
		return err
	}
	if err := ff.Start(); err != nil {
		errPipe.Close()
		return err
	}
	prog := c.progressFn()
	var tail bytes.Buffer
	scanChunks(errPipe, "\r\n", 64<<10, func(line []byte) {
		text := string(line)
		if m := reOutTime.FindStringSubmatch(text); m != nil && srcDur > 0 {
			us, _ := strconv.ParseFloat(m[1], 64)
			prog(int(us / (srcDur * 1e6) * 100))
		} else if !strings.Contains(text, "=") && strings.TrimSpace(text) != "" {
			tail.WriteString(text + "\n")
		}
	})
	if err := ff.Wait(); err != nil {
		if ctx.Err() != nil {
			return ctx.Err()
		}
		return fmt.Errorf("ffmpeg failed: %s", last(strings.TrimSpace(tail.String()), 300))
	}
	return nil
}

// stdMkvmerge standardizes a Dolby Vision MKV: ffmpeg (6.1) drops the DV
// configuration when it writes an MKV, so ffmpeg only makes the AAC copies and
// SRT files, and mkvmerge puts them together with the file's own tracks.
func stdMkvmerge(ctx context.Context, c jobCtx, path, out string, streams []probeStream, sp stdPlan, srcDur float64, work string) error {
	var ff []string
	var aacFiles, subFiles []string
	subFile := map[int]string{} // kept-sub position -> extracted SRT
	for j, s := range sp.AACSources {
		f := filepath.Join(work, fmt.Sprintf("aac_%d.m4a", j))
		ff = append(ff, "-map", "0:"+strconv.Itoa(s.Index), "-c:a")
		ff = append(ff, aacArgs...)
		ff = append(ff, "-vn", "-sn", "-y", f)
		aacFiles = append(aacFiles, f)
	}
	for k, s := range sp.KeptSubs {
		if sp.SubCodec[k] != "srt" {
			continue
		}
		f := filepath.Join(work, fmt.Sprintf("sub_%d.srt", k))
		ff = append(ff, "-map", "0:"+strconv.Itoa(s.Index), "-c:s", "srt", "-y", f)
		subFile[k] = f
		subFiles = append(subFiles, f)
	}
	if len(ff) > 0 {
		in := []string{"-i", path}
		if dtsCoreOnly(sp) {
			in = []string{"-core_only", "1", "-i", path}
		}
		if err := runFFmpeg(ctx, c, srcDur, append(in, ff...)); err != nil {
			return err
		}
		for _, f := range subFiles {
			if b, err := os.ReadFile(f); err == nil {
				os.WriteFile(f, []byte(cleanSRTText(decodeSubBytes(b))), 0o600)
			}
		}
	}

	// ffprobe's streams -> mkvmerge's track ids, by their place among their kind.
	j, err := exec.CommandContext(ctx, "mkvmerge", "-J", path).Output()
	if err != nil {
		return fmt.Errorf("mkvmerge can't read %s", filepath.Base(path))
	}
	var info struct {
		Tracks []struct {
			ID   int    `json:"id"`
			Type string `json:"type"`
		} `json:"tracks"`
	}
	if err := json.Unmarshal(j, &info); err != nil {
		return err
	}
	ids := map[string][]int{}
	for _, t := range info.Tracks {
		k := map[string]string{"subtitles": "subtitle"}[t.Type]
		if k == "" {
			k = t.Type
		}
		ids[k] = append(ids[k], t.ID)
	}
	trackID := map[int]int{} // ffprobe index -> mkvmerge id
	seen := map[string]int{}
	for _, s := range streams {
		if s.Type == "video" && (s.Disp.Pic == 1 || s.Codec == "mjpeg" || s.Codec == "png") {
			continue // cover art: an attachment to mkvmerge
		}
		if n := seen[s.Type]; n < len(ids[s.Type]) {
			trackID[s.Index] = ids[s.Type][n]
		}
		seen[s.Type]++
	}
	idOf := func(s probeStream) (string, error) {
		id, ok := trackID[s.Index]
		if !ok {
			return "", fmt.Errorf("mkvmerge doesn't list stream %d of %s", s.Index, filepath.Base(path))
		}
		return strconv.Itoa(id), nil
	}

	vid, err := idOf(probeStream{Index: sp.VIdx})
	if err != nil {
		return err
	}
	order := []string{"0:" + vid}
	var audioIDs, subIDs []string
	for _, s := range sp.KeptAudio {
		id, err := idOf(s)
		if err != nil {
			return err
		}
		audioIDs = append(audioIDs, id)
		order = append(order, "0:"+id)
	}
	for f := range aacFiles {
		order = append(order, strconv.Itoa(1+f)+":0")
	}
	extra := 1 + len(aacFiles)
	for k, s := range sp.KeptSubs {
		if _, ok := subFile[k]; ok {
			order = append(order, strconv.Itoa(extra)+":0")
			extra++
			continue
		}
		id, err := idOf(s)
		if err != nil {
			return err
		}
		subIDs = append(subIDs, id)
		order = append(order, "0:"+id)
	}

	args := []string{"--gui-mode", "-o", out, "--video-tracks", vid}
	if len(audioIDs) > 0 {
		args = append(args, "--audio-tracks", strings.Join(audioIDs, ","))
	} else {
		args = append(args, "-A")
	}
	if len(subIDs) > 0 {
		args = append(args, "--subtitle-tracks", strings.Join(subIDs, ","))
	} else {
		args = append(args, "-S")
	}
	args = append(args, path)
	lang := func(l string) string {
		if l == "" {
			return "und"
		}
		return l
	}
	for j, f := range aacFiles {
		args = append(args, "--language", "0:"+lang(sp.AACSources[j].Tags.Language), "--track-name", "0:"+stdAACTitle,
			"--default-track-flag", "0:no", f)
	}
	for k, s := range sp.KeptSubs {
		f, ok := subFile[k]
		if !ok {
			continue
		}
		args = append(args, "--language", "0:"+lang(s.Tags.Language), "--default-track-flag", "0:no")
		if s.Tags.Title != "" {
			args = append(args, "--track-name", "0:"+s.Tags.Title)
		}
		if s.Disp.Forced == 1 {
			args = append(args, "--forced-display-flag", "0:yes")
		}
		if s.Disp.Hearing == 1 {
			args = append(args, "--hearing-impaired-flag", "0:yes")
		}
		args = append(args, f)
	}
	args = append(args, "--track-order", strings.Join(order, ","))

	mk := lowPrio(ctx, "mkvmerge", args...)
	mkOut, err := mk.StdoutPipe()
	if err != nil {
		return err
	}
	var tail bytes.Buffer
	if err := mk.Start(); err != nil {
		mkOut.Close()
		return err
	}
	scanProgress(mkOut, regexp.MustCompile(`#GUI#progress (\d+)%`), c.progressFn(), &tail)
	err = mk.Wait()
	var ee *exec.ExitError
	if err != nil && !(errors.As(err, &ee) && ee.ExitCode() == 1) { // 1 = warnings only
		if ctx.Err() != nil {
			return ctx.Err()
		}
		return fmt.Errorf("mkvmerge failed: %s", last(tail.String(), 300))
	}
	return nil
}
