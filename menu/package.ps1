# Builds and signs menu\out\RoboPasteMenu.msix with a new one-off certificate.
# The private key is deleted right after signing, so nobody (including us) can
# sign anything else that PCs trusting this certificate would accept.
# Only needed when AppxManifest.xml changes, not when the DLL or exe does.
$ErrorActionPreference = 'Stop'
$here = $PSScriptRoot
$out = Join-Path $here 'out'
$kit = 'C:\Program Files (x86)\Windows Kits\10\bin\10.0.26100.0\x64'
New-Item -ItemType Directory -Force $out, "$here\package\Assets" | Out-Null

Add-Type -AssemblyName System.Drawing
$ico = New-Object Drawing.Icon "$env:LOCALAPPDATA\Programs\RoboPaste\RoboPaste.ico", 64, 64
foreach ($n in 44, 150) {
    $b = New-Object Drawing.Bitmap $n, $n
    $g = [Drawing.Graphics]::FromImage($b)
    $g.InterpolationMode = 'HighQualityBicubic'
    $g.DrawImage($ico.ToBitmap(), 0, 0, $n, $n)
    $b.Save("$here\package\Assets\$n.png")
}

$msix = "$out\RoboPasteMenu.msix"
# /nv: RoboPaste.exe and the DLL live outside the package.
& "$kit\makeappx.exe" pack /o /nv /d "$here\package" /p $msix
if ($LASTEXITCODE) { throw 'makeappx failed' }

$cert = New-SelfSignedCertificate -Type Custom -Subject 'CN=RoboPaste Local Build' -KeyUsage DigitalSignature `
    -KeyExportPolicy NonExportable -CertStoreLocation Cert:\CurrentUser\My -NotAfter (Get-Date).AddYears(10) `
    -TextExtension '2.5.29.37={text}1.3.6.1.5.5.7.3.3', '2.5.29.19={text}'
try {
    & "$kit\signtool.exe" sign /fd SHA256 /sha1 $cert.Thumbprint $msix
    if ($LASTEXITCODE) { throw 'signtool failed' }
    Export-Certificate -Cert $cert -FilePath "$out\RoboPasteMenu.cer" | Out-Null
    Set-Content "$out\thumbprint.txt" $cert.Thumbprint -NoNewline -Encoding ascii
} finally {
    Remove-Item "Cert:\CurrentUser\My\$($cert.Thumbprint)" -DeleteKey
}
"signed with $($cert.Thumbprint); key deleted: $(-not (Test-Path "Cert:\CurrentUser\My\$($cert.Thumbprint)"))"
