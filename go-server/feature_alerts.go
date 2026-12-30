package main

import (
	"encoding/json"
	"log"
	"math"
	"net/http"
	"os"
	"strconv"

	"github.com/go-chi/chi/v5"

	"nats-explorer/internal/alerts"
	"nats-explorer/internal/auth"
	"nats-explorer/internal/filter"
	"nats-explorer/internal/handler"
	"nats-explorer/internal/message"
	"nats-explorer/internal/ws"
)

// alertsEvent pushes the active alerts and the changes since the last push
// to every tab. The JSON tags are the wire format (shared/src/alerts.ts);
// MessagePack uses the same names.
type alertsEvent struct {
	Type   string         `json:"type"`
	Active []alerts.Alert `json:"active"`
	Events []alerts.Event `json:"events,omitempty"`
}

// visibleAlerts and visibleEvents narrow the REST answers the way the
// websocket push is narrowed.
func visibleAlerts(d *deps, req *http.Request, list []alerts.Alert) []alerts.Alert {
	out := make([]alerts.Alert, 0, len(list))
	for _, a := range list {
		if handler.MayUse(d.store, req, a.ConnID) {
			out = append(out, a)
		}
	}
	return out
}

func visibleEvents(d *deps, req *http.Request, list []alerts.Event) []alerts.Event {
	out := make([]alerts.Event, 0, len(list))
	for _, e := range list {
		if handler.MayUse(d.store, req, e.ConnID) {
			out = append(out, shownEvent(e, auth.FromContext(req.Context()).RunsServer()))
		}
	}
	return out
}

// shownEvent leaves out why a notification failed for who may not change the
// rules: the reason names where it was sent.
func shownEvent(e alerts.Event, runsServer bool) alerts.Event {
	if e.WebhookError != "" && !runsServer {
		e.WebhookError = "the notification could not be sent"
	}
	return e
}

// shownRules are the rules without where they send to, for who may not
// change them: whoever has the URL of a webhook can post to it.
func shownRules(req *http.Request, rules []alerts.Rule) []alerts.Rule {
	if auth.FromContext(req.Context()).RunsServer() {
		return rules
	}
	out := make([]alerts.Rule, len(rules))
	for i, r := range rules {
		r.Webhook, r.WebhookFormat, r.Email = "", "", ""
		out[i] = r
	}
	return out
}

// ScopeFor narrows the alerts to what a tab may see.
func (e alertsEvent) ScopeFor(r ws.Rights) interface{} {
	out := alertsEvent{Type: e.Type, Active: []alerts.Alert{}}
	for _, a := range e.Active {
		if r.MaySee(a.ConnID) {
			out.Active = append(out.Active, a)
		}
	}
	for _, ev := range e.Events {
		if r.MaySee(ev.ConnID) {
			out.Events = append(out.Events, shownEvent(ev, r.RunsServer))
		}
	}
	return out
}

// alertsKey is where the rules live in the settings store, maintenanceKey
// where the maintenance windows do.
const (
	alertsKey      = alerts.SettingsKey
	maintenanceKey = "ne.alerts.maintenance.v1"
)

// smtpFromEnv reads the mail server an alert rule with recipients needs.
// SMTP_HOST switches it on; SMTP_PORT defaults to 587, SMTP_FROM to the
// user, and SMTP_USER with SMTP_PASS are optional for a relay that needs
// none.
func smtpFromEnv() alerts.SMTP {
	s := alerts.SMTP{Host: os.Getenv("SMTP_HOST"), User: os.Getenv("SMTP_USER"), Pass: os.Getenv("SMTP_PASS"), From: os.Getenv("SMTP_FROM")}
	if p, err := strconv.Atoi(os.Getenv("SMTP_PORT")); err == nil && p > 0 {
		s.Port = p
	}
	if s.From == "" {
		s.From = s.User
	}
	return s
}

const (
	alertsTestLimit = 200
	// A pattern with a wildcard is read through its literal prefix, whose
	// newest messages can be mostly other subjects; read wider than the
	// sample so it still fills up.
	alertsTestScan    = 25 * alertsTestLimit
	alertsTestMatches = 5
	alertsEventLimit  = 200
)

// Alert rules watch the message flow: a CEL expression that must not hold on
// a subject, or a subject that must not fall silent. The engine sits on the
// record hook, the browser learns about changes over the websocket.
func init() {
	registerFeature(feature{
		name: "alerts",
		api: func(r chi.Router, d *deps) {
			engine := alerts.New()
			engine.OnChange = func(active []alerts.Alert, events []alerts.Event) {
				d.hub.Broadcast(alertsEvent{Type: "alerts", Active: active, Events: events})
			}
			if d.settings != nil {
				loadAlertRules(d, engine)
				loadMaintenance(d, engine)
			}
			if mail := smtpFromEnv(); mail.Host != "" {
				engine.Mail = mail.Mailer()
				log.Printf("Alert emails go through %s", mail.Host)
			}
			d.onRecord(engine.Observe)
			engine.Start()
			d.onShutdown(engine.Stop)

			save := func(w http.ResponseWriter, rules []alerts.Rule) bool {
				if err := engine.SetRules(rules); err != nil {
					featureError(w, http.StatusBadRequest, err.Error())
					return false
				}
				saveAlertRules(d, rules)
				engine.Flush()
				return true
			}

			// Rules and maintenance windows hold for every connection: a rule
			// sends what it matches on any of them to its webhook.
			all := r.With(func(next http.Handler) http.Handler {
				return http.HandlerFunc(func(w http.ResponseWriter, req *http.Request) {
					if !auth.FromContext(req.Context()).RunsServer() {
						featureError(w, http.StatusForbidden, "this account may not change what holds for every connection")
						return
					}
					next.ServeHTTP(w, req)
				})
			})

			r.Get("/alerts", func(w http.ResponseWriter, req *http.Request) {
				featureJSON(w, map[string]interface{}{"active": visibleAlerts(d, req, engine.Active())})
			})
			r.Get("/alerts/rules", func(w http.ResponseWriter, req *http.Request) {
				featureJSON(w, map[string]interface{}{"rules": shownRules(req, engine.Rules())})
			})
			r.Get("/alerts/events", func(w http.ResponseWriter, req *http.Request) {
				limit := alertsEventLimit
				if n, err := strconv.Atoi(req.URL.Query().Get("limit")); err == nil && n > 0 {
					limit = min(n, 1000)
				}
				featureJSON(w, map[string]interface{}{"events": visibleEvents(d, req, engine.Events(limit))})
			})

			all.Put("/alerts/rules", func(w http.ResponseWriter, req *http.Request) {
				var body []alerts.Rule
				if err := json.NewDecoder(http.MaxBytesReader(w, req.Body, 1<<20)).Decode(&body); err != nil {
					featureError(w, http.StatusBadRequest, "invalid JSON body")
					return
				}
				if !save(w, body) {
					return
				}
				featureJSON(w, map[string]interface{}{"rules": engine.Rules()})
			})

			all.Put("/alerts/rules/{id}", func(w http.ResponseWriter, req *http.Request) {
				id := chi.URLParam(req, "id")
				var rule alerts.Rule
				if err := json.NewDecoder(http.MaxBytesReader(w, req.Body, 1<<20)).Decode(&rule); err != nil {
					featureError(w, http.StatusBadRequest, "invalid JSON body")
					return
				}
				rule.ID = id
				rules := engine.Rules()
				replaced := false
				for i := range rules {
					if rules[i].ID == id {
						rules[i] = rule
						replaced = true
						break
					}
				}
				if !replaced {
					rules = append(rules, rule)
				}
				if !save(w, rules) {
					return
				}
				featureJSON(w, rule)
			})

			all.Delete("/alerts/rules/{id}", func(w http.ResponseWriter, req *http.Request) {
				id := chi.URLParam(req, "id")
				rules := engine.Rules()
				out := rules[:0]
				for _, r := range rules {
					if r.ID != id {
						out = append(out, r)
					}
				}
				if len(out) == len(rules) {
					featureError(w, http.StatusNotFound, "no such rule")
					return
				}
				if !save(w, out) {
					return
				}
				w.WriteHeader(http.StatusNoContent)
			})

			// Seen: the alert stays until it resolves, but stops counting as
			// new. The key travels in the body, because it holds the subject.
			r.Post("/alerts/ack", func(w http.ResponseWriter, req *http.Request) {
				var body struct {
					Key   string `json:"key"`
					Acked *bool  `json:"acked"`
				}
				if err := decodeJSON(w, req, &body); err != nil {
					return
				}
				acked := body.Acked == nil || *body.Acked
				for _, a := range engine.Active() {
					if a.Key == body.Key && !handler.MayUse(d.store, req, a.ConnID) {
						featureError(w, http.StatusNotFound, "no such alert")
						return
					}
				}
				by := auth.FromContext(req.Context()).Name
				if !engine.Ack(body.Key, by, acked) {
					featureError(w, http.StatusNotFound, "no such alert")
					return
				}
				engine.Flush()
				featureJSON(w, map[string]interface{}{"active": visibleAlerts(d, req, engine.Active())})
			})

			// Maintenance windows: planned silence for a line that is down
			// on purpose. The whole list is replaced, as the rules are.
			r.Get("/alerts/maintenance", func(w http.ResponseWriter, req *http.Request) {
				featureJSON(w, map[string]interface{}{"windows": engine.Maintenance()})
			})
			all.Put("/alerts/maintenance", func(w http.ResponseWriter, req *http.Request) {
				var body []alerts.Maintenance
				if err := json.NewDecoder(http.MaxBytesReader(w, req.Body, 1<<20)).Decode(&body); err != nil {
					featureError(w, http.StatusBadRequest, "invalid JSON body")
					return
				}
				if err := engine.SetMaintenance(body); err != nil {
					featureError(w, http.StatusBadRequest, err.Error())
					return
				}
				saveJSON(d, maintenanceKey, engine.Maintenance())
				engine.Flush()
				featureJSON(w, map[string]interface{}{"windows": engine.Maintenance()})
			})

			// Try a rule against what is already recorded, so an expression
			// can be checked before it is saved.
			r.Post("/alerts/rules/{id}/test", func(w http.ResponseWriter, req *http.Request) {
				var rule alerts.Rule
				if err := json.NewDecoder(http.MaxBytesReader(w, req.Body, 1<<20)).Decode(&rule); err != nil {
					featureError(w, http.StatusBadRequest, "invalid JSON body")
					return
				}
				rule.ID = chi.URLParam(req, "id")
				if err := alerts.Validate(&rule); err != nil {
					featureError(w, http.StatusBadRequest, err.Error())
					return
				}
				var prog *filter.Program
				if rule.Expr != "" {
					p, err := filter.Compile(rule.Expr)
					if err != nil {
						featureError(w, http.StatusBadRequest, err.Error())
						return
					}
					prog = p
				}
				sampled, matches := testAlertRule(d, req, rule, prog)
				out := map[string]interface{}{"sampled": len(sampled), "matched": len(matches)}
				if len(matches) > alertsTestMatches {
					matches = matches[:alertsTestMatches]
				}
				if matches == nil {
					matches = []message.NatsMessage{} // [] on the wire, not null
				}
				out["matches"] = matches
				if len(sampled) == 0 {
					out["note"] = "nothing recorded yet for this pattern; the rule still applies to new messages"
				}
				featureJSON(w, out)
			})
		},
	})
}

// testAlertRule samples the recorded messages of a rule's pattern and returns
// them together with the ones the expression matches (newest first). The
// database, when it is on, still holds what came before a restart; memory
// starts empty again.
func testAlertRule(d *deps, req *http.Request, rule alerts.Rule, prog *filter.Program) (sampled, matched []message.NatsMessage) {
	for _, prefix := range alertSamplePrefixes(d, rule.Pattern) {
		for _, st := range handler.VisibleStatuses(d.store, req) {
			var recorded []message.NatsMessage
			if db := d.tee.DB(); db != nil {
				part, err := db.Search(req.Context(), st.ID, prefix, "", 0, math.MaxInt64, alertsTestScan)
				if err != nil {
					log.Printf("alerts: rule test reads memory, database failed: %v", err)
				}
				recorded = part
			}
			if len(recorded) == 0 {
				recorded = d.history.Search(st.ID, prefix, "", alertsTestScan, 0)
			}
			taken := 0
			for _, m := range recorded {
				if taken == alertsTestLimit {
					break
				}
				if !alerts.MatchSubject(rule.Pattern, m.Subject) {
					continue
				}
				taken++
				sampled = append(sampled, m)
				if prog == nil || prog.MatchMessage(&m) {
					matched = append(matched, m)
				}
			}
		}
	}
	return sampled, matched
}

// alertSamplePrefixes are the history branches a pattern can be sampled from.
// A pattern that starts with a wildcard has no literal prefix of its own, so
// the subscribed patterns of the open connections stand in for it.
func alertSamplePrefixes(d *deps, pattern string) []string {
	if p := alerts.LiteralPrefix(pattern); p != "" {
		return []string{p}
	}
	seen := map[string]bool{}
	var out []string
	for _, st := range d.store.AllStatuses() {
		for _, sub := range st.Subscriptions {
			p := alerts.LiteralPrefix(sub)
			if p == "" || seen[p] {
				continue
			}
			seen[p] = true
			out = append(out, p)
		}
	}
	return out
}

func loadAlertRules(d *deps, engine *alerts.Engine) {
	entries, err := d.settings.All()
	if err != nil {
		log.Printf("alerts: cannot read settings: %v", err)
		return
	}
	raw, ok := entries[alertsKey]
	if !ok {
		return
	}
	var rules []alerts.Rule
	if err := json.Unmarshal(raw, &rules); err != nil {
		log.Printf("alerts: saved rules unreadable: %v", err)
		return
	}
	if err := engine.SetRules(rules); err != nil {
		log.Printf("alerts: saved rules rejected: %v", err)
	}
}

func saveAlertRules(d *deps, rules []alerts.Rule) { saveJSON(d, alertsKey, rules) }

func saveJSON(d *deps, key string, v any) {
	if d.settings == nil {
		return
	}
	raw, err := json.Marshal(v)
	if err != nil {
		return
	}
	if err := d.settings.Set(key, raw); err != nil {
		log.Printf("alerts: cannot save %s: %v", key, err)
	}
}

func loadMaintenance(d *deps, engine *alerts.Engine) {
	raw, ok := d.settings.Get(maintenanceKey)
	if !ok {
		return
	}
	var list []alerts.Maintenance
	if err := json.Unmarshal(raw, &list); err != nil {
		log.Printf("alerts: saved maintenance windows unreadable: %v", err)
		return
	}
	if err := engine.SetMaintenance(list); err != nil {
		log.Printf("alerts: saved maintenance windows rejected: %v", err)
	}
}
