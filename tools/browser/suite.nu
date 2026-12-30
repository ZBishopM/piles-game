# Batería tras cada cambio del cliente: cada prueba, su resultado y las líneas con ✘/FALLO/errores.
#   nu browser/suite.nu [local|beta]      (desde tools/; capturas en la carpeta temporal)
def main [base = "local"] {
  cd ($env.FILE_PWD)
  let out = ($env.TEMP? | default "/tmp" | path join "piles-suite")
  mkdir $out
  for p in [mesa-mas.mjs arrastre.mjs toques.mjs peleas.mjs vigilante.mjs verifica.mjs espectador.mjs pistas.mjs bus.mjs accesible.mjs] {
    let r = (do { with-env { OUT: $out } { node $p $"--base=($base)" $out } } | complete)
    let txt = $"($r.stdout)\n($r.stderr)"
    let malas = ($txt | lines | where {|l| $l =~ '✘|FALLO|MAL |Error|errores: \[' } | first 8)
    print $"── ($p): código ($r.exit_code) · (($txt | lines | where {|l| $l =~ '✔|OK|ok ' } | length)) ok"
    if ($malas | is-not-empty) { print ($malas | str join "\n") }
    print ($txt | lines | where {|l| $l | str trim | is-not-empty } | last 1 | str join "")
  }
}
