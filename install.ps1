# Установщик PC Dock (Windows): скачивает релиз, проверяет SHA256SUMS, ставит бинарники в %USERPROFILE%\.pcdock\bin.
#   irm https://raw.githubusercontent.com/toxic-sunflower/pc-dock/main/install.ps1 | iex
#   .\install.ps1 -Version v0.1.0-alpha.2     без версии берётся самый свежий релиз (в том числе альфа)
param([string]$Version = $env:PCDOCK_VERSION)
$ErrorActionPreference = 'Stop'
$repo = 'toxic-sunflower/pc-dock'
$home_dir = if ($env:PCDOCK_HOME) { $env:PCDOCK_HOME } else { Join-Path $env:USERPROFILE '.pcdock' }

if (-not $Version) {
  $Version = (Invoke-RestMethod "https://api.github.com/repos/$repo/releases?per_page=1")[0].tag_name
}
if ($Version -notmatch '^v[0-9][a-zA-Z0-9._-]*$') { throw 'недопустимый тег релиза' }
$name = "pcdock-$Version-windows-x86_64"
$server = "pcdock-server-$Version.apk"
$base = "https://github.com/$repo/releases/download/$Version"
$tmp = Join-Path ([IO.Path]::GetTempPath()) ([Guid]::NewGuid())
New-Item -ItemType Directory $tmp | Out-Null
try {
  Write-Host "Скачиваю $name"
  Invoke-WebRequest "$base/$name.zip" -OutFile "$tmp\$name.zip"
  Invoke-WebRequest "$base/$server" -OutFile "$tmp\$server"
  Invoke-WebRequest "$base/SHA256SUMS" -OutFile "$tmp\SHA256SUMS"
  foreach ($filename in "$name.zip", $server) {
    $line = Get-Content "$tmp\SHA256SUMS" | Where-Object {
      $fields = $_ -split '\s+', 2
      $fields.Count -eq 2 -and $fields[1].TrimStart('*') -ceq $filename
    } | Select-Object -First 1
    if (-not $line) { throw "в SHA256SUMS нет $filename" }
    $want = ($line -split '\s+')[0]
    $have = (Get-FileHash -LiteralPath "$tmp\$filename" -Algorithm SHA256).Hash
    if ($want -ne $have) { throw "контрольная сумма $filename не совпала" }
  }

  Expand-Archive "$tmp\$name.zip" -DestinationPath $tmp
  $bin = Join-Path $home_dir 'bin'
  New-Item -ItemType Directory -Force $bin | Out-Null
  foreach ($b in 'pcdockd', 'pcdock-autod', 'pcdock-check', 'pcdock-probe') {
    Copy-Item "$tmp\$name\$b.exe" $bin -Force
  }
  $docs = Join-Path $home_dir 'docs'
  New-Item -ItemType Directory -Force $docs | Out-Null
  Copy-Item "$tmp\$name\docs\*" $docs -Recurse -Force
  Copy-Item -LiteralPath "$tmp\$server" (Join-Path $home_dir 'server-adb.apk') -Force

  Write-Host "Установлено в $bin (версия $Version)"
  $envKey = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey('Environment')
  try {
    $userPath = $envKey.GetValue('Path', $null, [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
    $kind = if ($null -eq $userPath) { [Microsoft.Win32.RegistryValueKind]::ExpandString } else { $envKey.GetValueKind('Path') }
    if (([Environment]::ExpandEnvironmentVariables([string]$userPath) -split ';') -notcontains $bin) {
      $newPath = (@($userPath, $bin) | Where-Object { $_ }) -join ';'
      $envKey.SetValue('Path', $newPath, $kind)
      Write-Host 'Каталог сохранён в PATH пользователя.'
    }
    if (($env:Path -split ';') -notcontains $bin) { $env:Path = "$env:Path;$bin" }
  } finally { $envKey.Dispose() }
  Write-Host "APK сервера ADB: $home_dir\server-adb.apk"
  Write-Host "Проверка телефонов: pcdock-check. Документация: $docs\README.md"
} finally {
  Remove-Item -Recurse -Force $tmp -ErrorAction SilentlyContinue
}
