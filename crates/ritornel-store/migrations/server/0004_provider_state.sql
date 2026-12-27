-- A pause follows the provider, including a change of mirror. '*' covers
-- providers connected later. Resuming does not change any deadline.
CREATE TABLE provider_pause (
  provider TEXT PRIMARY KEY CHECK (length(provider) > 0)
) STRICT;

CREATE TABLE provider_wait (
  bucket TEXT NOT NULL CHECK (length(bucket) > 0),
  cause TEXT NOT NULL CHECK (cause IN ('provider', 'search', 'hub')),
  until_ms INTEGER NOT NULL,
  PRIMARY KEY (bucket, cause)
) STRICT;

-- Only the last failure for this exact input. A changed input does not
-- inherit its predecessor's retry time.
CREATE TABLE provider_attempt (
  subject TEXT NOT NULL CHECK (length(subject) > 0),
  provider TEXT NOT NULL CHECK (length(provider) > 0),
  operation TEXT NOT NULL CHECK (length(operation) > 0),
  input_version BLOB NOT NULL CHECK (length(input_version) > 0),
  failed_at_ms INTEGER NOT NULL,
  failure TEXT NOT NULL CHECK (length(failure) > 0),
  retry_at_ms INTEGER NOT NULL CHECK (retry_at_ms >= failed_at_ms),
  PRIMARY KEY (subject, provider, operation, input_version)
) STRICT;
