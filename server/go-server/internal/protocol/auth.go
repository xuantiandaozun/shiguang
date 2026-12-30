package protocol

import "fmt"

// RelayPartSize matches shiguang-protocol RELAY_PART_SIZE (8 MiB).
const RelayPartSize uint64 = 8 * 1024 * 1024

func RelayObject(id string, part uint64) string {
	if part == 0 {
		return id
	}
	return fmt.Sprintf("%s-%d", id, part)
}

type RegisterDeviceRequest struct {
	BootstrapToken string  `json:"bootstrap_token"`
	InviteToken    *string `json:"invite_token,omitempty"`
	DeviceID       string  `json:"device_id"`
	DeviceName     string  `json:"device_name"`
	Platform       string  `json:"platform"`
	Arch           string  `json:"arch"`
}

type RegisterDeviceResponse struct {
	DeviceID      string `json:"device_id"`
	DeviceToken   string `json:"device_token"`
	ServerID      string `json:"server_id"`
	ServerVersion string `json:"server_version"`
}

type WebLoginRequest struct {
	Token string `json:"token"`
}

type WebLoginResponse struct {
	SessionToken  string  `json:"session_token"`
	ServerID      string  `json:"server_id"`
	ServerVersion string  `json:"server_version"`
	ExpiresAt     *string `json:"expires_at"`
}

type CreateWebLinkTokenRequest struct {
	TTLHours uint64 `json:"ttl_hours"`
}

type CreateWebLinkTokenResponse struct {
	Token     string `json:"token"`
	ExpiresAt string `json:"expires_at"`
	TTLHours  uint64 `json:"ttl_hours"`
}

type CreateDeviceInviteRequest struct {
	TTLMinutes uint64 `json:"ttl_minutes"`
}

type CreateDeviceInviteResponse struct {
	InviteToken string `json:"invite_token"`
	ExpiresAt   string `json:"expires_at"`
	TTLMinutes  uint64 `json:"ttl_minutes"`
}

type DeviceInfo struct {
	DeviceID   string `json:"device_id"`
	DeviceName string `json:"device_name"`
	Platform   string `json:"platform"`
	Arch       string `json:"arch"`
	Online     bool   `json:"online"`
	LastSeenAt string `json:"last_seen_at"`
	CreatedAt  string `json:"created_at"`
}

type HealthResponse struct {
	Status           string  `json:"status"`
	ServerID         string  `json:"server_id"`
	Version          string  `json:"version"`
	UptimeSecs       uint64  `json:"uptime_secs"`
	MemoryRSSKB      *uint64 `json:"memory_rss_kb"`
	ActiveTasks      int     `json:"active_tasks"`
	ConnectedDevices int     `json:"connected_devices"`
}
