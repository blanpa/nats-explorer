package audit

import (
	"net/http/httptest"
	"testing"
)

// The address a request came from stays in the log, whatever its headers say.
func TestClientIP(t *testing.T) {
	for _, c := range []struct{ header, value, want string }{
		{"Accept", "x", "10.0.0.5"},
		{"X-Real-IP", "1.2.3.4", "1.2.3.4 (via 10.0.0.5)"},
		{"X-Forwarded-For", "6.6.6.6, 1.2.3.4", "1.2.3.4 (via 10.0.0.5)"},
		{"X-Real-IP", "nonsense", "10.0.0.5"},
		{"X-Real-IP", "10.0.0.5", "10.0.0.5"},
		{"True-Client-IP", "1.2.3.4", "10.0.0.5"},
	} {
		r := httptest.NewRequest("POST", "/", nil)
		r.RemoteAddr = "10.0.0.5:4711"
		r.Header.Set(c.header, c.value)
		if got := clientIP(r); got != c.want {
			t.Errorf("%s %q: %q, want %q", c.header, c.value, got, c.want)
		}
	}
}
