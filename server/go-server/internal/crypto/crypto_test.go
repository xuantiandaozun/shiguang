package crypto

import (
	"strings"
	"testing"
)

func TestVaultRoundtrip(t *testing.T) {
	var key [32]byte
	for i := range key {
		key[i] = 7
	}
	v := NewVault(key)
	enc, err := v.Encrypt("sk-secret-key-123")
	if err != nil {
		t.Fatalf("Encrypt failed: %v", err)
	}
	if !strings.HasPrefix(enc, "enc:v1:") {
		t.Fatalf("expected enc:v1: prefix, got %s", enc)
	}
	if strings.Contains(enc, "sk-secret") {
		t.Fatalf("ciphertext leaked plaintext")
	}
	dec, err := v.Decrypt(enc)
	if err != nil {
		t.Fatalf("Decrypt failed: %v", err)
	}
	if dec != "sk-secret-key-123" {
		t.Fatalf("got %q, want %q", dec, "sk-secret-key-123")
	}
	// Plaintext passthrough (unencrypted legacy items)
	plain, err := v.Decrypt(`{"a":1}`)
	if err != nil || plain != `{"a":1}` {
		t.Fatalf("passthrough failed: %q, %v", plain, err)
	}
}
