# Writes each signed cab's signature hash into the MsiDigitalSignature row `wix msi inscribe`
# made for its Media row; inscribe writes the certificate only. Arguments: the MSI.
$ErrorActionPreference = 'Stop'
Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
public static class SimiCabHash {
    [DllImport("msi.dll", CharSet = CharSet.Unicode)]
    static extern int MsiGetFileSignatureInformation(string path, uint flags, out IntPtr cert, byte[] hash, ref uint size);
    [DllImport("crypt32.dll")]
    static extern bool CertFreeCertificateContext(IntPtr cert);

    public static byte[] Of(string path) {
        uint size = 256;
        var hash = new byte[size];
        int result = Read(path, hash, ref size);
        if (result == unchecked((int)0x800700EA)) {
            hash = new byte[size];
            result = Read(path, hash, ref size);
        }
        if (result != 0) throw new Exception("MsiGetFileSignatureInformation " + result + " " + path);
        Array.Resize(ref hash, (int)size);
        return hash;
    }

    static int Read(string path, byte[] hash, ref uint size) {
        IntPtr cert;
        int result = MsiGetFileSignatureInformation(path, 1, out cert, hash, ref size);
        if (cert != IntPtr.Zero) CertFreeCertificateContext(cert);
        return result;
    }
}
'@
$msi = (Resolve-Path -LiteralPath $args[0]).Path
$folder = Split-Path -Parent $msi
$installer = New-Object -ComObject WindowsInstaller.Installer
$database = $installer.OpenDatabase($msi, 1)
$media = $database.OpenView('SELECT `DiskId`, `Cabinet` FROM `Media`')
$media.Execute()
$cabinets = @()
while ($null -ne ($row = $media.Fetch())) {
    if ($row.StringData(2)) { $cabinets += , @($row.IntegerData(1), $row.StringData(2)) }
}
$media.Close()
foreach ($cabinet in $cabinets) {
    $disk, $name = $cabinet
    $hash = [SimiCabHash]::Of((Join-Path $folder $name))
    $file = Join-Path ([IO.Path]::GetTempPath()) ("simi-cab-hash-{0}-{1}.bin" -f $PID, $disk)
    [IO.File]::WriteAllBytes($file, $hash)
    $view = $database.OpenView("SELECT ``Table``, ``SignObject``, ``DigitalCertificate_``, ``Hash`` FROM ``MsiDigitalSignature`` WHERE ``Table`` = 'Media' AND ``SignObject`` = '$disk'")
    $view.Execute()
    $signature = $view.Fetch()
    if ($null -eq $signature) { throw "no MsiDigitalSignature row for disk $disk ($name)" }
    $signature.SetStream(4, $file)
    $view.Modify(2, $signature)
    $view.Close()
    Remove-Item -LiteralPath $file
}
$database.Commit()
