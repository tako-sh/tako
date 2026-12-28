package tako

import (
	"net/url"
	"sort"
)

// DB is a private PostgreSQL connection bound in tako.toml.
// Use sql.Open("pgx", main.DSN()) with pgx/stdlib.
type DB struct {
	// URL includes the binding credential. Treat it as a secret.
	URL string
}

// DSN returns a native PostgreSQL URL.
func (d DB) DSN() string { return d.URL }

// String redacts credentials.
func (d DB) String() string               { return "tako.DB{URL: [REDACTED]}" }
func (d DB) GoString() string             { return d.String() }
func (d DB) MarshalJSON() ([]byte, error) { return []byte(`{"url":"[REDACTED]"}`), nil }

// GetDB returns the database bound to this app as name.
func GetDB(name string) (DB, bool) {
	if bootstrap == nil {
		return DB{}, false
	}
	connection, ok := bootstrap.Databases[name]
	if !ok {
		return DB{}, false
	}
	if connection.URL == "unix:///run/tako/db.sock" {
		var err error
		connection.URL, err = databaseURL()
		if err != nil {
			return DB{}, false
		}
	}
	endpoint, err := url.Parse(connection.URL)
	if err != nil || endpoint.Hostname() != "127.0.0.1" || endpoint.Port() == "" || connection.AuthToken == "" {
		return DB{}, false
	}
	dsn := url.URL{Scheme: "postgresql", Host: endpoint.Host, User: url.UserPassword("tako", connection.AuthToken), Path: "/tako", RawQuery: "sslmode=disable"}
	return DB{URL: dsn.String()}, true
}

// DBNames returns the names of this app's database bindings, sorted.
func DBNames() []string {
	if bootstrap == nil {
		return nil
	}
	names := make([]string, 0, len(bootstrap.Databases))
	for name := range bootstrap.Databases {
		names = append(names, name)
	}
	sort.Strings(names)
	return names
}
