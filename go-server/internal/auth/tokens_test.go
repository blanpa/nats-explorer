package auth

import (
	"slices"
	"testing"
)

// A token sees no more than whoever makes it.
func TestNarrowed(t *testing.T) {
	maker := Identity{Connections: []string{"plant-?", "lab*"}}
	for _, c := range []struct{ wanted, want []string }{
		{nil, maker.Connections},
		{[]string{" , "}, maker.Connections},
		{[]string{"lab*", "plant-1"}, []string{"lab*", "plant-1"}},
	} {
		if got, err := maker.narrowed(c.wanted); err != nil || !slices.Equal(got, c.want) {
			t.Errorf("narrowed(%q) = %q, %v", c.wanted, got, err)
		}
	}
	for _, bad := range []string{"prod", "lab,*", "lab1,prod", "plant-*", "plant-[!x]"} {
		if got, err := maker.narrowed([]string{bad}); err == nil {
			t.Errorf("narrowed(%q) = %q", bad, got)
		}
	}
	for _, c := range []struct {
		connections []string
		want        bool
	}{{nil, false}, {[]string{"prod"}, false}, {[]string{"lab1", "prod"}, false}, {[]string{"lab1"}, true}} {
		if got := maker.manages(Token{Connections: c.connections}); got != c.want {
			t.Errorf("manages(%q) = %v", c.connections, got)
		}
	}
	if got, _ := (Identity{}).narrowed([]string{"a,b"}); !slices.Equal(got, []string{"a", "b"}) {
		t.Errorf("an unrestricted maker: %q", got)
	}
}
