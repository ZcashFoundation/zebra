# shellcheck shell=bash
# Shared bounded ephemeral-SSH helper for GCE test instances (`block-project-ssh-keys=true`).
# Callers must set INSTANCE_NAME and ZONE; optional SSH_KEY_EXPIRE_AFTER and
# SSH_COMMAND_TIMEOUT_SECONDS override the defaults.

instance_ssh() {
  timeout --kill-after=10s "${SSH_COMMAND_TIMEOUT_SECONDS:-60}" \
    gcloud compute ssh "${INSTANCE_NAME}" \
      --zone "${ZONE}" \
      --tunnel-through-iap \
      --quiet \
      --ssh-key-expire-after="${SSH_KEY_EXPIRE_AFTER:-1h}" \
      --ssh-flag="-o ServerAliveInterval=5" \
      --ssh-flag="-o ServerAliveCountMax=3" \
      --ssh-flag="-o ConnectionAttempts=20" \
      --ssh-flag="-o ConnectTimeout=5" \
      --command="$1" < /dev/null
}
