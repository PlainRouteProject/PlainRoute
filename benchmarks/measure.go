// Local HTTP/1.1 closed-loop test for Plainroute. Run inside a container with --network none.
// One outstanding request per persistent connection, no pipelining, no retries.
package main

import (
	"bufio"
	"bytes"

	"encoding/json"
	"fmt"
	"io"
	"math"
	"net"
	"net/http"
	"os"
	"slices"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"time"
)

const origin = "127.0.0.1:19871"
const request = "GET /bench HTTP/1.1\r\nHost: example.test\r\nUser-Agent: plainroute-local\r\nAccept: */*\r\n\r\n"

var payload = bytes.Repeat([]byte("PlainrouteTest01"), 64)
var served atomic.Int64
var opened atomic.Int64

type client struct {
	net.Conn
	r    *bufio.Reader
	data [1024]byte
}

func (c *client) req() error {
	c.SetDeadline(time.Now().Add(5 * time.Second))
	if _, e := io.WriteString(c.Conn, request); e != nil {
		return e
	}
	status, e := c.r.ReadSlice('\n')
	if e != nil {
		return e
	}
	if !bytes.HasPrefix(status, []byte("HTTP/1.1 200 ")) {
		return fmt.Errorf("status: %q", status)
	}
	sizeOK := false
	for {
		s, e := c.r.ReadSlice('\n')
		if e != nil {
			return e
		}
		if len(s) == 2 {
			break
		}
		if bytes.EqualFold(s, []byte("content-length: 1024\r\n")) {
			sizeOK = true
		}
	}
	if !sizeOK {
		return fmt.Errorf("wrong length")
	}
	if _, e := io.ReadFull(c.r, c.data[:]); e != nil {
		return e
	}
	if !bytes.Equal(c.data[:], payload) {
		return fmt.Errorf("wrong payload")
	}
	return nil
}
func connect(kind string) (*client, error) {
	dst := map[string]string{"direct": origin, "http": "127.0.0.1:19872"}[kind]
	conn, e := net.DialTimeout("tcp4", dst, 5*time.Second)
	if e != nil {
		return nil, e
	}
	c := &client{Conn: conn, r: bufio.NewReader(conn)}
	if e = c.req(); e != nil {
		c.Close()
		return nil, e
	}
	return c, nil
}
func check(e error) {
	if e != nil {
		panic(e)
	}
}

// NGINX keeps workers in child processes. Include them in both samples.
func children(pid string) []string {
	b, e := os.ReadFile("/proc/" + pid + "/task/" + pid + "/children")
	check(e)
	return strings.Fields(string(b))
}
func cpu(pid string) int64 {
	b, e := os.ReadFile("/proc/" + pid + "/stat")
	check(e)
	f := strings.Fields(string(b))
	u, _ := strconv.ParseInt(f[13], 10, 64)
	s, _ := strconv.ParseInt(f[14], 10, 64)
	total := u + s
	if pid != "self" {
		for _, id := range children(pid) {
			total += cpu(id)
		}
	}
	return total
}
func rss(pid string) int64 {
	b, e := os.ReadFile("/proc/" + pid + "/status")
	check(e)
	for _, line := range strings.Split(string(b), "\n") {
		if strings.HasPrefix(line, "VmRSS:") {
			v, _ := strconv.ParseInt(strings.Fields(line)[1], 10, 64)
			for _, id := range children(pid) {
				v += rss(id)
			}
			return v
		}
	}
	return 0
}

type record struct {
	Label, Kind                                                                                 string
	Concurrency, Seconds, OK, Errors                                                            int
	Elapsed, RPS, P50ms, P95ms, P99ms, MaxMs, MeanMs, ProxyCPU, DriverAndOriginCPU, ProxyRSSMiB float64
	BackRequests, BackConnects                                                                  int64
	FirstError                                                                                  string
	FiveSecondOK                                                                                []int
}

func bench(kind string, n, warm, duration int, label string) record {
	if n > 2048 || n < 1 || duration > 90 || duration < 1 || warm < 1 || warm > 10 {
		panic("bounds")
	}
	pid := os.Getenv(strings.ToUpper(kind) + "_PID")
	if kind != "direct" && pid == "" {
		panic("missing pid")
	}
	clients := make([]*client, n)
	defer func() {
		for _, c := range clients {
			if c != nil {
				c.Close()
			}
		}
	}()
	// Keep per-client counts to avoid a shared counter on the timed path.
	windows := make([][18]int, n)
	var wg sync.WaitGroup
	// Stagger initial connects outside the timed interval.
	sem := make(chan bool, 32)
	for i := range clients {
		sem <- true
		wg.Add(1)
		go func() { defer func() { <-sem; wg.Done() }(); c, e := connect(kind); check(e); clients[i] = c }()
	}
	wg.Wait()
	warmend := time.Now().Add(time.Duration(warm) * time.Second)
	var ready sync.WaitGroup
	ready.Add(n)
	var start, end time.Time
	begin := make(chan struct{})
	lat := make([][]int32, n)
	errors := make([]error, n)
	done := make([]time.Time, n)
	for i, c := range clients {
		wg.Add(1)
		go func() {
			defer wg.Done()
			local := make([]int32, 0, (duration*100000)/n+1)
			for time.Now().Before(warmend) {
				check(c.req())
			}
			ready.Done()
			<-begin
			for {
				t := time.Now()
				if !t.Before(end) {
					break
				}
				err := c.req()
				last := time.Now()
				done[i] = last
				if err != nil {
					errors[i] = err
					break
				}
				if last.Before(end) {
					windows[i][int(last.Sub(start)/(5*time.Second))]++
				}
				local = append(local, int32(last.Sub(t).Microseconds()))
			}
			lat[i] = local
		}()
	}
	ready.Wait()
	var pcpu int64
	if pid != "" {
		pcpu = cpu(pid)
	}
	gcpu := cpu("self")
	before := served.Load()
	openedBefore := opened.Load()
	start = time.Now()
	end = start.Add(time.Duration(duration) * time.Second)
	close(begin)
	wg.Wait()
	elapsedEnd := end
	rec := record{Kind: kind, Concurrency: n, Seconds: duration, Label: label, BackRequests: served.Load() - before, BackConnects: opened.Load() - openedBefore}
	rec.FiveSecondOK = make([]int, duration/5)
	for i, ls := range lat {
		for j := range rec.FiveSecondOK {
			rec.FiveSecondOK[j] += windows[i][j]
		}
		if done[i].After(elapsedEnd) {
			elapsedEnd = done[i]
		}
		if errors[i] != nil {
			rec.Errors++
			if rec.FirstError == "" {
				rec.FirstError = errors[i].Error()
			}
		}
		rec.OK += len(ls)
	}
	rec.Elapsed = elapsedEnd.Sub(start).Seconds()
	rec.DriverAndOriginCPU = float64(cpu("self")-gcpu) / rec.Elapsed
	if pid != "" {
		rec.ProxyCPU = float64(cpu(pid)-pcpu) / rec.Elapsed
		rec.ProxyRSSMiB = float64(rss(pid)) / 1024
	}
	rec.RPS = float64(rec.OK) / rec.Elapsed
	merged := make([]int32, 0, rec.OK)
	var sum int64
	for _, ls := range lat {
		merged = append(merged, ls...)
		for _, v := range ls {
			sum += int64(v)
		}
	}
	if len(merged) > 0 {
		slices.Sort(merged)
		q := func(x float64) float64 { return float64(merged[int(math.Ceil(float64(rec.OK)*x))-1]) / 1000 }
		rec.P50ms, rec.P95ms, rec.P99ms, rec.MaxMs = q(.5), q(.95), q(.99), q(1)
		rec.MeanMs = float64(sum) / float64(rec.OK) / 1000
	}
	return rec
}
func main() {
	if len(payload) != 1024 {
		panic("size")
	}
	ln, e := net.Listen("tcp4", origin)
	check(e)
	srv := &http.Server{ConnState: func(_ net.Conn, st http.ConnState) {
		if st == http.StateNew {
			opened.Add(1)
		}
	}, Handler: http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.Method != "GET" || r.URL.RequestURI() != "/bench" {
			http.Error(w, "path", 400)
			return
		}
		served.Add(1)
		w.Header().Set("Content-Type", "application/octet-stream")
		w.Header().Set("Content-Length", "1024")
		w.Write(payload)
	})}
	go srv.Serve(ln)
	defer srv.Close()
	out, e := os.OpenFile("/out/"+os.Getenv("RUN")+".jsonl", os.O_CREATE|os.O_EXCL|os.O_WRONLY, 0644)
	check(e)
	defer out.Close()
	run := func(kind string, n, warm, d int, label string) record {
		row := bench(kind, n, warm, d, label)
		check(json.NewEncoder(out).Encode(row))
		fmt.Printf("%-8s %-6s c=%4d %2ds %8.0f OK/s p50 %6.3f p95 %6.3f p99 %7.3f ms CPU %3.0f%% RSS %.1f MiB OK=%d err=%d origin=%d conns=%d %s\n", label, kind, n, d, row.RPS, row.P50ms, row.P95ms, row.P99ms, row.ProxyCPU, row.ProxyRSSMiB, row.OK, row.Errors, row.BackRequests, row.BackConnects, row.FirstError)
		if row.Errors > 0 || row.BackRequests != int64(row.OK) || row.OK == 0 {
			panic("invalid sample")
		}
		return row
	}
	for _, a := range os.Args[1:] {
		var n, w, d int
		parts := strings.Split(a, ",")
		if len(parts) != 5 {
			panic("usage: kind,concurrency,warmup,seconds,label")
		}
		n, e = strconv.Atoi(parts[1])
		check(e)
		w, e = strconv.Atoi(parts[2])
		check(e)
		d, e = strconv.Atoi(parts[3])
		check(e)
		run(parts[0], n, w, d, parts[4])
	}
}
