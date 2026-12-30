package oss

import (
	"crypto/hmac"
	"crypto/sha256"
	"encoding/hex"
	"fmt"
	"net/url"
	"os"
	"sort"
	"strconv"
	"strings"
	"time"
)

const (
	DefaultBucket = "shiguang-device-relay-1462059990432848"
	DefaultRegion = "cn-chengdu"
)

type Credentials struct {
	AccessKeyID     string
	AccessKeySecret string
	Bucket          string
	Region          string
}

func LoadFromEnv() (Credentials, bool) {
	id := strings.TrimSpace(os.Getenv("SHIGUANG_OSS_ACCESS_KEY_ID"))
	secret := strings.TrimSpace(os.Getenv("SHIGUANG_OSS_ACCESS_KEY_SECRET"))
	if id == "" || secret == "" {
		return Credentials{}, false
	}
	bucket := strings.TrimSpace(os.Getenv("SHIGUANG_OSS_BUCKET"))
	if bucket == "" {
		bucket = DefaultBucket
	}
	region := strings.TrimSpace(os.Getenv("SHIGUANG_OSS_REGION"))
	if region == "" {
		region = DefaultRegion
	}
	return Credentials{
		AccessKeyID:     id,
		AccessKeySecret: secret,
		Bucket:          bucket,
		Region:          region,
	}, true
}

// PresignV4 generates an Aliyun OSS V4 presigned URL for the given HTTP method and object key.
// Compatible with reqsign-aliyun-oss SigningVersion::V4.
func PresignV4(cred Credentials, method, objectKey string, expires time.Duration, now time.Time) (string, error) {
	if cred.AccessKeyID == "" || cred.AccessKeySecret == "" {
		return "", fmt.Errorf("OSS 凭证未配置")
	}
	method = strings.ToUpper(strings.TrimSpace(method))
	objectKey = strings.TrimPrefix(objectKey, "/")
	if now.IsZero() {
		now = time.Now().UTC()
	} else {
		now = now.UTC()
	}
	expSecs := int64(expires.Seconds())
	if expSecs <= 0 {
		expSecs = 3600
	}
	if expSecs > 604800 {
		expSecs = 604800
	}

	region := strings.TrimPrefix(cred.Region, "oss-")
	host := fmt.Sprintf("%s.oss-%s.aliyuncs.com", cred.Bucket, region)
	dateStr := now.Format("20060102")
	isoDate := now.Format("20060102T150405Z")
	scope := fmt.Sprintf("%s/%s/oss/aliyun_v4_request", dateStr, region)
	credential := fmt.Sprintf("%s/%s", cred.AccessKeyID, scope)

	qParams := map[string]string{
		"x-oss-signature-version": "OSS4-HMAC-SHA256",
		"x-oss-credential":        credential,
		"x-oss-date":              isoDate,
		"x-oss-expires":           strconv.FormatInt(expSecs, 10),
	}

	keys := make([]string, 0, len(qParams))
	for k := range qParams {
		keys = append(keys, k)
	}
	sort.Strings(keys)
	var cqParts []string
	for _, k := range keys {
		cqParts = append(cqParts, ossURIEncode(k, true)+"="+ossURIEncode(qParams[k], true))
	}
	canonicalQuery := strings.Join(cqParts, "&")
	canonicalURI := "/" + cred.Bucket + "/" + ossURIEncode(objectKey, false)

	canonicalReq := strings.Join([]string{
		method,
		canonicalURI,
		canonicalQuery,
		"", // CanonicalHeaders (none required for query presign)
		"", // AdditionalHeaders
		"UNSIGNED-PAYLOAD",
	}, "\n")

	reqHash := sha256.Sum256([]byte(canonicalReq))
	stringToSign := strings.Join([]string{
		"OSS4-HMAC-SHA256",
		isoDate,
		scope,
		hex.EncodeToString(reqHash[:]),
	}, "\n")

	kDate := hmacSHA256([]byte("aliyun_v4"+cred.AccessKeySecret), dateStr)
	kRegion := hmacSHA256(kDate, region)
	kService := hmacSHA256(kRegion, "oss")
	kSigning := hmacSHA256(kService, "aliyun_v4_request")
	signature := hex.EncodeToString(hmacSHA256(kSigning, stringToSign))

	u := &url.URL{
		Scheme:   "https",
		Host:     host,
		RawPath:  "/" + ossURIEncode(objectKey, false),
		Path:     "/" + objectKey,
		RawQuery: canonicalQuery + "&x-oss-signature=" + signature,
	}
	return u.String(), nil
}

func hmacSHA256(key []byte, data string) []byte {
	h := hmac.New(sha256.New, key)
	_, _ = h.Write([]byte(data))
	return h.Sum(nil)
}

func ossURIEncode(s string, encodeSlash bool) string {
	var b strings.Builder
	for i := 0; i < len(s); i++ {
		c := s[i]
		isUnreserved := (c >= 'A' && c <= 'Z') || (c >= 'a' && c <= 'z') || (c >= '0' && c <= '9') ||
			c == '-' || c == '_' || c == '.' || c == '~'
		if isUnreserved || (!encodeSlash && c == '/') {
			b.WriteByte(c)
		} else {
			fmt.Fprintf(&b, "%%%02X", c)
		}
	}
	return b.String()
}
