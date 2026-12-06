#!/usr/bin/env bash
set -euo pipefail

app=${1:?Usage: sign-macos-app.sh Typlo.app}
team=${TYPLO_MACOS_TEAM_ID:-}

if [[ -z "$team" ]]; then
    printf '%s\n' '::warning::Typlo is signed ad hoc. macOS privacy permissions may need to be granted again after installing a new build.'
    /usr/bin/codesign --force --sign - "$app"
    /usr/bin/codesign --verify --deep --strict "$app"
    exit 0
fi

if [[ ! "$team" =~ ^[A-Z0-9]{10}$ ]]; then
    printf '%s\n' 'TYPLO_MACOS_TEAM_ID must be a 10-character Apple Developer Team ID.' >&2
    exit 1
fi

identity=$(
    /usr/bin/security find-identity -v -p codesigning |
        awk -v team="$team" '
            !found && /"Developer ID Application:/ && $NF == "(" team ")\"" {
                print $2
                found = 1
            }
        '
)
if [[ -z "$identity" ]]; then
    printf 'No valid Developer ID Application signing identity for team %s in the runner keychain.\n' "$team" >&2
    exit 1
fi

/usr/bin/codesign --force --sign "$identity" --options runtime --timestamp "$app"
requirement="anchor apple generic and identifier \"com.bitcodepro.typlo\" and certificate 1[field.1.2.840.113635.100.6.2.6] exists and certificate leaf[field.1.2.840.113635.100.6.1.13] exists and certificate leaf[subject.OU] = \"$team\""
/usr/bin/codesign --verify --deep --strict -R "$requirement" "$app"
