package main

import (
	"bytes"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"
)

func TestProgressFnComputesETA(t *testing.T) {
	for _, c := range []struct {
		p       int
		elapsed time.Duration
		want    int64
	}{
		{1, time.Minute, 0},        // too little done to say
		{50, 3 * time.Second, 0},   // too soon to say
		{25, 10 * time.Second, 30}, // a quarter in 10 s: 30 s left
		{50, 60 * time.Second, 60},
		{100, time.Hour, 0},
	} {
		if got := stepETA(c.p, c.elapsed); got != c.want {
			t.Errorf("stepETA(%d, %v) = %d, want %d", c.p, c.elapsed, got, c.want)
		}
	}

	c := stdTestEngine(t, "eta1")
	c.set(true, func(j *Job) { j.EtaSec, j.ETA = 999, "16m39s" }) // left over from the download
	c.phase(Converting, "Standardizing")
	j, _ := c.e.store.Get("eta1")
	if j.EtaSec != 0 || j.ETA != "" || j.Started == 0 || j.State != Converting {
		t.Fatalf("phase should clear the old ETA and start the clock: %+v", j)
	}
	prog := c.progressFn()
	prog(10) // the first tick: under 4 s in, no ETA yet
	if j, _ = c.e.store.Get("eta1"); j.Progress != 10 || j.EtaSec != 0 {
		t.Fatalf("first tick: %d%% eta %d", j.Progress, j.EtaSec)
	}
	prog(100) // the end always lands, and clears the ETA
	if j, _ = c.e.store.Get("eta1"); j.Progress != 100 || j.EtaSec != 0 || j.ETA != "" {
		t.Fatalf("finished step: %d%% eta %d %q", j.Progress, j.EtaSec, j.ETA)
	}
}

func TestSettingsStdBpsProtected(t *testing.T) {
	if (Settings{}).stdBps() != 35e6 || (Settings{AvgStdBps: 80e6}).stdBps() != 80e6 {
		t.Fatal("stdBps: default or learned value wrong")
	}
	e := testEngine(t)
	e.aria = &Aria2{endpoint: "http://mock/jsonrpc", hc: &http.Client{Transport: rtFunc(func(r *http.Request) (*http.Response, error) {
		return jsonResp(`{"jsonrpc":"2.0","id":"m","result":"OK"}`), nil
	})}}
	e.settings.s = Settings{MaxConcurrent: 1, AvgBps: 9e6, AvgStdBps: 60e6}
	srv := &Server{e: e, p: &Player{c: &Catalog{items: map[string]*Item{}}, w: newTestWatch(), t: &TMDB{}}}
	req := httptest.NewRequest("POST", "/api/settings", bytes.NewBufferString(`{"max_concurrent":2,"avg_std_bps":1,"avg_bps":1}`))
	req.Header.Set("Content-Type", "application/json")
	rec := httptest.NewRecorder()
	srv.routes().ServeHTTP(rec, req)
	if rec.Code != 200 {
		t.Fatalf("%d %s", rec.Code, rec.Body.String())
	}
	got := e.settings.get()
	if got.MaxConcurrent != 2 || got.AvgBps != 9e6 || got.AvgStdBps != 60e6 {
		t.Fatalf("learned speeds must survive a settings save: %+v", got)
	}

	// a long rewrite teaches the speed; a quick one doesn't
	c := jobCtx{e, "x"}
	sp := stdPlan{Needed: true}
	learnStdSpeed(c, sp, 10e6, time.Minute)
	if e.settings.get().AvgStdBps != 60e6 {
		t.Fatal("a small file shouldn't move the learned speed")
	}
	learnStdSpeed(c, sp, 1e9, 10*time.Second) // 100 MB/s
	if got := e.settings.get().AvgStdBps; got != 0.6*60e6+0.4*100e6 {
		t.Fatalf("moving average: %v", got)
	}
}

func TestEstimateStdSec(t *testing.T) {
	const gb = int64(1e9)
	if got := estimateStdSec(stdPlan{}, 10*gb, 50e6); got != 0 {
		t.Fatalf("already standard: %d", got)
	}
	remux := stdPlan{Needed: true, Remux: true}
	if got := estimateStdSec(remux, 10*gb, 50e6); got != 200 {
		t.Fatalf("remux of 10 GB at 50 MB/s: %d", got)
	}
	aac := stdPlan{Needed: true, AACSources: []probeStream{{}, {}}}
	if got := estimateStdSec(aac, 10*gb, 50e6); got != 400 {
		t.Fatalf("two Stereo AAC copies: %d", got)
	}
	if got := estimateStdSec(remux, 1000, 50e6); got != 5 {
		t.Fatalf("a tiny file still takes a few seconds: %d", got)
	}
	if got := stdNeedBytes(10 * gb); got != 11*gb {
		t.Fatalf("need for 10 GB (a tenth more): %d", got)
	}
	if got := stdNeedBytes(100 << 20); got != 150<<20 {
		t.Fatalf("need for 100 MiB (at least 50 MiB more): %d", got)
	}
	if got := stdNeedBytes(50 * gb); got != 50*gb+1<<30 {
		t.Fatalf("need for 50 GB (at most 1 GiB more): %d", got)
	}

	// from a link's probe, before it downloads
	sp, err := stdPlanFromInfos([]StreamInfo{{Index: 1, Type: "audio", Codec: "eac3", Lang: "eng", Channels: 6, Default: true}}, "mkv")
	if err != nil || !sp.Needed || len(sp.AACSources) != 1 {
		t.Fatalf("plan from infos: %+v %v", sp, err)
	}
	sp, _ = stdPlanFromInfos([]StreamInfo{{Index: 1, Type: "audio", Codec: "aac", Lang: "eng", Channels: 2}}, "mp4")
	if sp.Needed {
		t.Fatalf("an AAC MP4 is already standard: %+v", sp)
	}
}

func TestManagerTracksIncludesEstimates(t *testing.T) {
	srv, h, src := stdServer(t)
	oldFree := stdFree
	stdFree = func(string) int64 { return 500e9 }
	t.Cleanup(func() { stdFree = oldFree })
	srv.e.settings.s.AvgStdBps = 40e6
	code, r := call(t, h, "GET", "/api/manager/tracks/m1", "")
	if code != 200 {
		t.Fatalf("%d %v", code, r)
	}
	sz := size(src)
	if r["size"] != float64(sz) || r["free_bytes"] != 500e9 || r["need_bytes"] != float64(stdNeedBytes(sz)) || r["std_bps"] != 40e6 {
		t.Fatalf("estimates: %v", r)
	}
	if est, _ := r["est_sec"].(float64); est < 5 {
		t.Fatalf("est_sec: %v", r["est_sec"])
	}
	if r["aac_adds"] != float64(1) || r["streams"] == nil || r["summary"] == nil {
		t.Fatalf("existing fields: %v", r)
	}
	// a hand-made choice re-plans: no audio is refused, dropping the subtitle shows
	_, r = call(t, h, "GET", "/api/manager/tracks/m1?audio=&subs=2", "")
	if !strings.Contains(r["plan_error"].(string), "audio") {
		t.Fatalf("no audio: %v", r["plan_error"])
	}
	_, r = call(t, h, "GET", "/api/manager/tracks/m1?audio=1&subs=", "")
	if r["drops"] != float64(1) || !strings.Contains(strings.ToLower(r["summary"].(string)), "drops 1 track") {
		t.Fatalf("dropping the subtitle: %v %v", r["drops"], r["summary"])
	}
}
