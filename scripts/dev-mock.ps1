#Requires -Version 7
<#
.SYNOPSIS
    Development tool: fills a poolgate that already runs with `serve --mock` with fake
    accounts, keys and traffic, so that every screen of the web UI has something to show. It
    starts nothing itself, and works only against the mock upstream, which exists only in a
    build with the `mock` feature (release builds do not have it):
        cargo run -p poolgate --features mock -- serve --mock

.DESCRIPTION
    Signs in the four mock Claude accounts through the admin API (alpha, bravo and charlie in
    pool "default", redteam in pool "redteam"), one mock ChatGPT account (codex-pro, pool
    "default", signed in by pasting the address the browser ends on) and adds one API-key
    account on the mock's OpenRouter-like backend (openrouter, pools "default" and "paid",
    daily cap 2 USD, models "or-*" routed to it directly). It creates five device keys, two of
    them allowed to pay, pushes alpha close to its limit through the mock, then sends a few
    hundred requests so every screen of the web UI has something to show: Claude-Code-shaped
    ones, Codex-CLI-shaped ones, and paid ones (a routed "or-sonnet" model, and a key whose
    route holds only the paid account). The mock answers each session's first message on an
    account with a cache write and later ones with cache reads, so the cache badges show miss,
    partial and hit. Last, it makes the mock refuse one quota probe (HTTP 403) and probes
    charlie, so the refusal shows on that account as the real service would give it.

    Safe to run twice: accounts are signed in again (same account, fresh credentials), the
    API-key account is updated rather than duplicated, keys that already exist are updated and
    rotated rather than duplicated.

.EXAMPLE
    pwsh scripts/dev-mock.ps1 -AdminToken pga_...
#>
param(
    [string]$AdminUrl = 'http://127.0.0.1:8081',
    [string]$DataUrl = 'http://127.0.0.1:8080',
    [string]$MockUrl = 'http://127.0.0.1:8099',
    [string]$AdminToken = $env:POOLGATE_ADMIN_TOKEN,
    [int]$Requests = 300
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

if (-not $AdminToken) {
    throw 'Pass -AdminToken (the token the first `cargo run -p poolgate --features mock -- serve --mock` printed, or wrote to data-mock/admin-token.txt when its output was not a terminal) or set POOLGATE_ADMIN_TOKEN.'
}

$adminHeaders = @{ Authorization = "Bearer $AdminToken" }

function Invoke-Admin([string]$Method, [string]$Path, $Body = $null) {
    $params = @{ Method = $Method; Uri = "$AdminUrl$Path"; Headers = $adminHeaders; ContentType = 'application/json' }
    if ($null -ne $Body) { $params.Body = ($Body | ConvertTo-Json -Depth 10 -Compress) }
    # Arrays come back as one object: unroll them so callers see the elements.
    Invoke-RestMethod @params | ForEach-Object { $_ }
}

function Invoke-Mock([string]$Method, [string]$Path, $Body = $null) {
    $params = @{ Method = $Method; Uri = "$MockUrl$Path"; ContentType = 'application/json' }
    if ($null -ne $Body) { $params.Body = ($Body | ConvertTo-Json -Depth 10 -Compress) }
    # Arrays come back as one object: unroll them so callers see the elements.
    Invoke-RestMethod @params | ForEach-Object { $_ }
}

# Reachability first, with a clear message.
try { $null = Invoke-RestMethod "$AdminUrl/api/health" } catch { throw "poolgate admin API not reachable at ${AdminUrl}: $_" }
try { $null = Invoke-Mock GET '/__mock/accounts' } catch { throw "mock upstream not reachable at ${MockUrl}: $_" }
try { $null = Invoke-Admin GET '/api/settings' } catch { throw "the admin token was refused: $_" }

# Accounts: sign each one in exactly as the web UI does.
$accountPlan = [ordered]@{ alpha = @('default'); bravo = @('default'); charlie = @('default'); redteam = @('redteam') }
foreach ($name in $accountPlan.Keys) {
    $null = Invoke-Mock POST '/__mock/accounts' @{ name = $name }
    $start = Invoke-Admin POST '/api/accounts/login/start' @{}
    $query = [System.Web.HttpUtility]::ParseQueryString(([Uri]$start.authorize_url).Query)
    $code = (Invoke-Mock POST "/__mock/accounts/$name/code" @{ state = $query['state']; code_challenge = $query['code_challenge'] }).code
    $view = Invoke-Admin POST '/api/accounts/login/finish' @{ login_id = $start.login_id; code = $code; pools = $accountPlan[$name] }
    # A sign-in of a known account keeps its pools: put them back to the plan.
    $view = Invoke-Admin PATCH "/api/accounts/$($view.id)" @{ pools = $accountPlan[$name]; enabled = $true }
    Write-Host ("account {0,-8} pools={1,-8} state={2}" -f $view.name, ($view.pools -join ','), $view.state)
}

# A ChatGPT (Codex) account, signed in by paste: the mock's authorize page sends the browser
# to http://localhost:1455/auth/callback?code=...&state=..., and that whole address is pasted.
$null = Invoke-Mock POST '/__mock/codex/accounts' @{ name = 'codex-pro'; weekly_used_percent = 20 }
$start = Invoke-Admin POST '/api/accounts/login/start' @{ provider = 'codex'; pools = @('default') }
$browser = [System.Net.Http.HttpClient]::new([System.Net.Http.HttpClientHandler]@{ AllowAutoRedirect = $false })
$page = $browser.GetAsync("$($start.authorize_url)&account=codex-pro").GetAwaiter().GetResult()
if ([int]$page.StatusCode -ne 302) { throw "the mock ChatGPT authorize page answered $([int]$page.StatusCode)" }
$pasted = $page.Headers.Location.OriginalString
$browser.Dispose()
$view = Invoke-Admin POST '/api/accounts/login/finish' @{ login_id = $start.login_id; code = $pasted }
$view = Invoke-Admin PATCH "/api/accounts/$($view.id)" @{ pools = @('default'); enabled = $true }
Write-Host ("account {0,-8} pools={1,-8} state={2} provider={3}" -f $view.name, ($view.pools -join ','), $view.state, $view.provider)

# An API-key account on the mock's OpenRouter-like backend, paid per request (0.0125 USD).
$orKey = 'sk-or-v1-dev-mock-key-0000000000000001'
$null = Invoke-Mock POST '/__mock/openrouter/keys' @{ key = $orKey; cost_per_request = 0.0125; cost_in_stream = $false; limit = 20 }
$apiPlan = @{
    upstream_base = "$MockUrl/openrouter/api"
    model_map = @{ 'or-sonnet' = 'anthropic/claude-sonnet-4.5'; 'claude-sonnet-4-5' = 'anthropic/claude-sonnet-4.5' }
    direct_models = @('or-*')
    daily_cap_usd = 2
    prices = @(@{ pattern = 'anthropic/*'; input = 3000000; output = 15000000; cache_read = 300000; cache_write = 3750000 })
}
$paidAccount = Invoke-Admin GET '/api/accounts' | Where-Object { $_.name -eq 'openrouter' -and $_.kind -eq 'api_key' } | Select-Object -First 1
if ($paidAccount) {
    $paidAccount = Invoke-Admin PATCH "/api/accounts/$($paidAccount.id)" ($apiPlan + @{ api_key = $orKey; pools = @('default', 'paid'); enabled = $true })
} else {
    $paidAccount = Invoke-Admin POST '/api/accounts/apikey' ($apiPlan + @{ name = 'openrouter'; vendor = 'openrouter'; api_key = $orKey; pools = @('default', 'paid') })
}
Write-Host ("account {0,-8} pools={1,-8} state={2} kind={3} spend={4}" -f $paidAccount.name, ($paidAccount.pools -join ','), $paidAccount.state, $paidAccount.kind, $paidAccount.spend.today_usd)

# Keys: created once, then updated and rotated on later runs (a secret is never shown twice).
$keyPlan = @(
    @{ name = 'laptop-home'; owner = 'alice'; route = @('default'); weight = 4; allow_paid = $true; cap = $null }
    @{ name = 'laptop-work'; owner = 'alice'; route = @('default'); weight = 3; allow_paid = $false; cap = $null }
    @{ name = 'desktop-redteam'; owner = 'redteam'; route = @('redteam'); weight = 2; allow_paid = $false; cap = $null }
    @{ name = 'ci-runner'; owner = $null; route = @('default', 'redteam'); weight = 1; allow_paid = $false; cap = $null }
    @{ name = 'paid-only'; owner = 'alice'; route = @('paid'); weight = 0; allow_paid = $true; cap = 0.5 }
)
$existing = @(Invoke-Admin GET '/api/keys')
$keys = @()
foreach ($k in $keyPlan) {
    $found = $existing | Where-Object { $_.name -eq $k.name } | Select-Object -First 1
    if ($found) {
        $null = Invoke-Admin PATCH "/api/keys/$($found.id)" @{ owner = ($k.owner ?? ''); route = $k.route; enabled = $true; allow_paid = $k.allow_paid; paid_daily_cap_usd = $k.cap }
        $made = Invoke-Admin POST "/api/keys/$($found.id)/rotate"
    } else {
        $body = @{ name = $k.name; owner = $k.owner; route = $k.route; allow_paid = $k.allow_paid }
        if ($null -ne $k.cap) { $body.paid_daily_cap_usd = $k.cap }
        $made = Invoke-Admin POST '/api/keys' $body
    }
    $keys += [pscustomobject]@{
        Name = $k.name
        Presented = $made.presented
        Weight = $k.weight
        Sessions = @(1..3 | ForEach-Object { [guid]::NewGuid().ToString() })
    }
    Write-Host ("key     {0,-14} owner={1,-8} route={2} paid={3}" -f $k.name, ($k.owner ?? '-'), ($k.route -join ','), $k.allow_paid)
}

# Quotas: alpha starts just under the 95 % switch threshold, the others lower.
$null = Invoke-Mock POST '/__mock/accounts/alpha/quota' @{ utilization_5h = 0.93; utilization_7d = 0.41 }
$null = Invoke-Mock POST '/__mock/accounts/bravo/quota' @{ utilization_5h = 0.35; utilization_7d = 0.22 }
$null = Invoke-Mock POST '/__mock/accounts/charlie/quota' @{ utilization_5h = 0.12; utilization_7d = 0.08 }
$null = Invoke-Mock POST '/__mock/accounts/redteam/quota' @{ utilization_5h = 0.5; utilization_7d = 0.3 }
# One short-term rate limit, relayed to its client as is.
$null = Invoke-Mock POST '/__mock/accounts/bravo/fault' @{ fault = 'burst'; count = 1 }

# Traffic.
$models = @('claude-sonnet-4-5', 'claude-opus-4-1', 'claude-haiku-4-5')
$weighted = @($keys | Where-Object { $_.Weight -gt 0 } | ForEach-Object { $key = $_; 1..$key.Weight | ForEach-Object { $key } })
$laptopUuid = '00000000-0000-4000-8000-00000000d3e0'
$statuses = @{}
Write-Host "sending $Requests requests..."
for ($i = 0; $i -lt $Requests; $i++) {
    $key = $weighted | Get-Random
    $session = $key.Sessions | Get-Random
    $model = $models | Get-Random
    $stream = (Get-Random -Maximum 2) -eq 1
    $userId = @{ device_id = "dev-$($key.Name)"; account_uuid = $laptopUuid; session_id = $session } | ConvertTo-Json -Compress
    $body = @{
        model = $model
        max_tokens = 1024
        stream = $stream
        messages = @(@{ role = 'user'; content = ('Hello ' * (Get-Random -Minimum 5 -Maximum 400)) })
        metadata = @{ user_id = $userId }
    } | ConvertTo-Json -Depth 10 -Compress
    $headers = @{
        Authorization = 'Bearer dev-laptop-own-token'
        'anthropic-version' = '2023-06-01'
        'anthropic-beta' = 'claude-code-20250219,oauth-2025-04-20'
        'x-claude-code-session-id' = $session
    }
    $r = Invoke-WebRequest -Method POST -Uri "$DataUrl/d/$($key.Presented)/v1/messages?beta=true" -Headers $headers `
        -UserAgent 'poolgate-dev-mock/1 (Claude Code request shape)' -ContentType 'application/json' -Body $body -SkipHttpErrorCheck
    $statuses[[int]$r.StatusCode] = 1 + ($statuses[[int]$r.StatusCode] ?? 0)
}
Write-Host ('claude statuses: ' + (($statuses.GetEnumerator() | Sort-Object Name | ForEach-Object { "$($_.Name)=$($_.Value)" }) -join ' '))

# Codex CLI traffic on the ChatGPT account, through the same device keys.
$codexKeys = @($keys | Where-Object { $_.Name -in @('laptop-home', 'laptop-work', 'ci-runner') })
$statuses = @{}
for ($i = 0; $i -lt [math]::Max(1, [int]($Requests / 10)); $i++) {
    $key = $codexKeys | Get-Random
    $session = $key.Sessions | Get-Random
    $body = @{
        model = 'gpt-5.5'
        instructions = 'Answer briefly.'
        input = @(@{ type = 'message'; role = 'user'; content = @(@{ type = 'input_text'; text = ('Hello ' * (Get-Random -Minimum 5 -Maximum 200)) }) })
        stream = (Get-Random -Maximum 2) -eq 1
        store = $false
    } | ConvertTo-Json -Depth 10 -Compress
    $r = Invoke-WebRequest -Method POST -Uri "$DataUrl/d/$($key.Presented)/backend-api/codex/responses" -Headers @{ 'session-id' = $session } `
        -UserAgent 'poolgate-dev-mock/1 (Codex CLI request shape)' -ContentType 'application/json' -Body $body -SkipHttpErrorCheck
    $statuses[[int]$r.StatusCode] = 1 + ($statuses[[int]$r.StatusCode] ?? 0)
}
Write-Host ('codex statuses: ' + (($statuses.GetEnumerator() | Sort-Object Name | ForEach-Object { "$($_.Name)=$($_.Value)" }) -join ' '))

# Paid traffic: a model routed by name to the API-key account (laptop-home may pay), and a
# key whose route holds only that account, until its own 0.5 USD cap stops it.
$homeKey = $keys | Where-Object { $_.Name -eq 'laptop-home' }
$paidOnly = $keys | Where-Object { $_.Name -eq 'paid-only' }
$statuses = @{}
for ($i = 0; $i -lt [math]::Max(2, [int]($Requests / 10)); $i++) {
    $key = if ($i % 2 -eq 0) { $homeKey } else { $paidOnly }
    $model = if ($key -eq $homeKey) { 'or-sonnet' } else { 'claude-sonnet-4-5' }
    $session = $key.Sessions | Get-Random
    $body = @{
        model = $model
        max_tokens = 1024
        stream = (Get-Random -Maximum 2) -eq 1
        messages = @(@{ role = 'user'; content = ('Hello ' * (Get-Random -Minimum 5 -Maximum 200)) })
    } | ConvertTo-Json -Depth 10 -Compress
    $headers = @{ 'anthropic-version' = '2023-06-01'; 'x-claude-code-session-id' = $session }
    $r = Invoke-WebRequest -Method POST -Uri "$DataUrl/d/$($key.Presented)/v1/messages" -Headers $headers `
        -UserAgent 'poolgate-dev-mock/1 (Claude Code request shape)' -ContentType 'application/json' -Body $body -SkipHttpErrorCheck
    $statuses[[int]$r.StatusCode] = 1 + ($statuses[[int]$r.StatusCode] ?? 0)
}
Write-Host ('paid statuses: ' + (($statuses.GetEnumerator() | Sort-Object Name | ForEach-Object { "$($_.Name)=$($_.Value)" }) -join ' '))

# A quota probe the upstream refuses, as the real service may refuse a caller that is not
# the Claude CLI: the next usage call of the mock answers 403.
$null = Invoke-Mock POST '/__mock/usage/fault' @{ status = 403; count = 1 }
$charlie = Invoke-Admin GET '/api/accounts' | Where-Object { $_.name -eq 'charlie' } | Select-Object -First 1
if ($charlie) {
    $probed = Invoke-Admin POST "/api/accounts/$($charlie.id)/probe"
    Write-Host ("probe   {0,-8} outcome={1} http={2}" -f $probed.name, $probed.last_probe.outcome, $probed.last_probe.http_status)
}

# What came out.
Write-Host ''
foreach ($a in Invoke-Admin GET '/api/accounts') {
    $line = "{0,-22} {1,-7} {2,-10} 5h={3,5:P0} 7d={4,5:P0} sessions={5}" -f $a.name, $a.provider, $a.state, ($a.quota.five_hour.utilization ?? 0), ($a.quota.seven_day.utilization ?? 0), $a.active_sessions
    if ($a.kind -eq 'api_key') { $line += (" spend={0:N4}/{1} USD" -f $a.spend.today_usd, $a.spend.cap_usd) }
    Write-Host $line
}
foreach ($row in Invoke-Admin GET '/api/usage/summary?window=1h&group_by=key') {
    Write-Host ("{0,-14} requests={1,4} errors={2,3} tokens={3} paid={4} cost={5:N4} USD" -f $row.label, $row.requests, $row.errors, ($row.input_tokens + $row.output_tokens), $row.paid_requests, $row.cost_usd)
}
Write-Host ''
Write-Host "Web UI: $AdminUrl/"
