using System;
using System.IO;
using System.Management.Automation;
using System.Reflection;

// Desktop 1.4758 starts the configured helper directly with CreateProcess.
// Run the same USB authorization script inside this process so that its
// parent check still sees the actual official desktop.
internal static class ClaudeCredentialHost {
    private static int Main(string[] args) {
        if (args.Length != 0) return 1;
        try {
            using (var script = new StreamReader(Assembly.GetExecutingAssembly()
                       .GetManifestResourceStream("credential.ps1")))
            using (var shell = PowerShell.Create()) {
                shell.AddScript(script.ReadToEnd());
                var output = shell.Invoke();
                // Only the authorized branch returns a credential. HadErrors also
                // includes non-terminating errors, and script "exit 1" need not set it.
                var credential = output.Count == 1 ? output[0].BaseObject as string : null;
                if (String.IsNullOrWhiteSpace(credential)) return 1;
                Console.Out.Write(credential);
                return 0;
            }
        } catch { return 1; }
    }
}
