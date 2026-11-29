package main

import (
	"context"
	"encoding/json"
	"fmt"
	"math"
	"os"
	"os/exec"
	"path/filepath"
	"slices"
	"strconv"
	"strings"
	"sync"
)

// Legacy browser-compatibility fallback (when a browser sends no ?can= list)
// and shared helpers for Light copies and stream probing.

var browserAudio = set("aac", "mp3", "opus", "flac")

func browserVideo(m *MInfo) bool {
	return m != nil && (strings.HasPrefix(m.VCodec, "H.264") || strings.HasPrefix(m.VCodec, "HEVC")) &&
		m.Res != "4K" && m.HDR == ""
}

// playsInBrowser: the file plays in a browser as it is (fallback when ?can= is absent).
func playsInBrowser(m *MInfo) bool {
	return browserVideo(m) && (m.Container == "mp4" || m.Container == "m4v") && browserAudio[m.ACodec]
}

// heavy: 4K or HDR, the files a Light copy is for.
func heavy(m *MInfo) bool { return m != nil && (m.Res == "4K" || m.HDR != "") }

// ---------- Light copies ----------

// A title's Light copy sits in a hidden .light folder beside its file, with
// the same base name: "Movies/X (2020)/.light/X (2020).mp4". The catalog skips
// dot-folders, so it never shows up as a title of its own.
func lightDir(video string) string { return filepath.Join(filepath.Dir(video), ".light") }

func baseName(p string) string { return strings.TrimSuffix(filepath.Base(p), filepath.Ext(p)) }

// findLight returns the Light copy of a video, or "".
func findLight(video string) string {
	ents, _ := os.ReadDir(lightDir(video))
	return findLightFrom(video, ents)
}

func findLightFrom(video string, ents []os.DirEntry) string {
	base := baseName(video)
	for _, e := range ents {
		if !e.IsDir() && VideoExt[ext(e.Name())] && baseName(e.Name()) == base {
			return filepath.Join(lightDir(video), e.Name())
		}
	}
	return ""
}

// mainVideo finds the film or episode a Light job belongs to: into is the
// main file's library path (any extension, since MP4 conversion may change
// it) or a film's folder.
func mainVideo(into string) string {
	abs := filepath.Join(Media, into)
	if fi, err := os.Stat(abs); err == nil && fi.IsDir() {
		best := ""
		var bestSize int64
		ents, _ := os.ReadDir(abs)
		for _, e := range ents {
			if fi, err := e.Info(); err == nil && !e.IsDir() && VideoExt[ext(e.Name())] && fi.Size() > bestSize {
				best, bestSize = filepath.Join(abs, e.Name()), fi.Size()
			}
		}
		return best
	}
	base := baseName(abs)
	ents, _ := os.ReadDir(filepath.Dir(abs))
	for _, e := range ents {
		if !e.IsDir() && VideoExt[ext(e.Name())] && baseName(e.Name()) == base {
			return filepath.Join(filepath.Dir(abs), e.Name())
		}
	}
	return ""
}

func duration(ctx context.Context, p string) float64 {
	d, _ := strconv.ParseFloat(ffprobe(ctx, p, "-show_entries", "format=duration"), 64)
	return d
}

// sameCut: a Light copy must run as long as its film (within 2 s), or resume
// positions, Skip Intro and scrub pictures would all land in the wrong place.
func sameCut(a, b float64) bool { return a > 0 && b > 0 && math.Abs(a-b) <= 2 }

// ---------- making an MP4 ----------

type probeStream struct {
	Index    int    `json:"index"`
	Type     string `json:"codec_type"`
	Codec    string `json:"codec_name"`
	Profile  string `json:"profile"`
	Channels int    `json:"channels"`
	Duration string `json:"duration"`
	Tags     struct {
		Language string `json:"language"`
		Title    string `json:"title"`
		Handler  string `json:"handler_name"` // where an MP4 keeps a track's name
		Duration string `json:"DURATION"`
	} `json:"tags"`
	Disp struct {
		Default int `json:"default"`
		Forced  int `json:"forced"`
		Pic     int `json:"attached_pic"`
		Hearing int `json:"hearing_impaired"`
	} `json:"disposition"`
}

// StreamInfo is one audio or subtitle track as a person picks it (Probe, Manager).
type StreamInfo struct {
	Index    int    `json:"index"`
	Type     string `json:"type"` // "audio" | "subtitle"
	Codec    string `json:"codec"`
	Label    string `json:"label"`
	Lang     string `json:"lang,omitempty"`
	LangName string `json:"lang_name,omitempty"`
	Title    string `json:"title,omitempty"`
	Channels int    `json:"channels,omitempty"`
	Default  bool   `json:"default,omitempty"`
	Forced   bool   `json:"forced,omitempty"`
	SDH      bool   `json:"sdh,omitempty"`
	Picture  bool   `json:"picture,omitempty"`
}

var subLabels = map[string]string{"subrip": "SRT", "ass": "ASS", "ssa": "ASS", "webvtt": "WebVTT", "mov_text": "Text", "text": "Text",
	"hdmv_pgs_subtitle": "PGS (picture)", "dvd_subtitle": "VobSub (picture)", "dvb_subtitle": "DVB (picture)"}

// streamInfos lists a file's audio and subtitle tracks for a person to pick from.
func streamInfos(streams []probeStream) []StreamInfo {
	var out []StreamInfo
	for _, s := range streams {
		if s.Type != "audio" && s.Type != "subtitle" {
			continue
		}
		t := strings.ToLower(s.Tags.Title)
		si := StreamInfo{Index: s.Index, Type: s.Type, Codec: s.Codec, Lang: s.Tags.Language, LangName: langName(s.Tags.Language),
			Title: s.Tags.Title, Default: s.Disp.Default == 1}
		if s.Type == "audio" {
			si.Label, si.Channels = audioLabel(s.Codec, s.Profile, s.Channels), s.Channels
		} else {
			si.Label = subLabels[s.Codec]
			if si.Label == "" {
				si.Label = strings.ToUpper(s.Codec)
			}
			si.Picture = pictureSub[s.Codec]
			si.Forced = s.Disp.Forced == 1 || strings.Contains(t, "forced")
			si.SDH = s.Disp.Hearing == 1 || strings.Contains(t, "sdh") || strings.Contains(t, "hearing") ||
				slices.Contains(strings.FieldsFunc(t, func(r rune) bool { return r < 'a' || r > 'z' }), "cc")
		}
		out = append(out, si)
	}
	return out
}

func probeStreams(ctx context.Context, p string) ([]probeStream, error) {
	out, err := exec.CommandContext(ctx, "ffprobe", "-v", "error", "-show_entries",
		"stream=index,codec_type,codec_name,profile,channels,duration:stream_tags=language,title,handler_name,DURATION:stream_disposition=default,forced,attached_pic,hearing_impaired",
		"-of", "json", p).Output()
	if err != nil {
		return nil, fmt.Errorf("can't read %s", filepath.Base(p))
	}
	var r struct{ Streams []probeStream }
	if err := json.Unmarshal(out, &r); err != nil {
		return nil, err
	}
	for i, s := range r.Streams {
		if h := s.Tags.Handler; s.Tags.Title == "" && h != "" && !strings.HasSuffix(h, "Handler") {
			r.Streams[i].Tags.Title = h
		}
	}
	return r.Streams, nil
}

// probeStreamsKept: the same, remembered until the file changes. Opening a
// title asks for its tracks every time, and ffprobe is a disk seek on the server.
var (
	probeKeptMu sync.Mutex
	probeKept   = map[string]keptProbe{}
)

type keptProbe struct {
	size, mtime int64
	streams     []probeStream
}

func probeStreamsKept(ctx context.Context, p string) ([]probeStream, error) {
	size, mtime, ok := fileKey(p)
	probeKeptMu.Lock()
	k, have := probeKept[p]
	probeKeptMu.Unlock()
	if ok && have && k.size == size && k.mtime == mtime {
		return k.streams, nil
	}
	s, err := probeStreams(ctx, p)
	if err == nil && ok {
		probeKeptMu.Lock()
		if len(probeKept) > 500 {
			clear(probeKept)
		}
		probeKept[p] = keptProbe{size, mtime, s}
		probeKeptMu.Unlock()
	}
	return s, err
}

var textSubs = set("subrip", "ass", "ssa", "webvtt", "mov_text", "text")

func isEnglish(lang string) bool {
	l := strings.ToLower(lang)
	return l == "eng" || l == "en" || strings.HasPrefix(l, "en-")
}

func isCommentary(title string) bool { return strings.Contains(strings.ToLower(title), "comment") }
