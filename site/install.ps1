# Paraglide installer for Windows 10/11 (preview):
#   irm https://priyanshusaini105.github.io/paraglide/install.ps1 | iex
# Installs to %LOCALAPPDATA%\Programs\Paraglide, adds a Start menu shortcut, and downloads the
# Whisper speech model (466 MB) unless it's already there. Running it again upgrades Paraglide and
# keeps your model and .env.
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'  # Invoke-WebRequest is far faster without its progress bar
$repo = 'priyanshusaini105/paraglide'
$dir = Join-Path $env:LOCALAPPDATA 'Programs\Paraglide'
$tmp = Join-Path ([IO.Path]::GetTempPath()) ("paraglide-" + [guid]::NewGuid())
New-Item -ItemType Directory -Force $tmp, (Join-Path $dir 'models') | Out-Null
try {
  Write-Host 'Downloading the latest Paraglide...'
  Invoke-WebRequest "https://github.com/$repo/releases/latest/download/paraglide-windows-x86_64.zip" -OutFile "$tmp\p.zip"
  Expand-Archive "$tmp\p.zip" -DestinationPath $tmp -Force
  $src = Join-Path $tmp 'paraglide-windows-x86_64'
  # Everything but your own files: the model and .env stay.
  foreach ($f in 'paraglide.exe', 'README.md', '.env.example', 'LICENSE-MIT', 'LICENSE-APACHE') { Copy-Item (Join-Path $src $f) $dir -Force }
  $model = Join-Path $dir 'models\ggml-small.bin'
  if (-not (Test-Path $model) -or (Get-Item $model).Length -eq 0) {
    Write-Host 'Downloading the speech model (466 MB, once)...'
    Invoke-WebRequest 'https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-small.bin' -OutFile "$model.part"
    Move-Item "$model.part" $model -Force
  }
  $lnk = Join-Path ([Environment]::GetFolderPath('Programs')) 'Paraglide.lnk'
  $s = (New-Object -ComObject WScript.Shell).CreateShortcut($lnk)
  $s.TargetPath = Join-Path $dir 'paraglide.exe'
  $s.WorkingDirectory = $dir
  $s.Description = 'Say it, your computer does it'
  $s.Save()
} finally {
  Remove-Item -Recurse -Force $tmp -ErrorAction SilentlyContinue
}
Write-Host ''
Write-Host 'Paraglide is installed: open it from the Start menu.'
Write-Host 'It starts in dry run. The first time, paste your OpenRouter key in Settings (the gear).'
Write-Host "To check your setup: & '$dir\paraglide.exe' doctor"
