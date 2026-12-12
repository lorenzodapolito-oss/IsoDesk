# IsoDesk

Clone di UltraISO in Rust (interfaccia egui, tutta in italiano, colori pastello). Crea, apre, modifica ed estrae immagini **ISO 9660** con nomi lunghi **Joliet** e avvio **El Torito**.

## Cosa fa
- **Apri** `.iso` / `.img` / `.bin` (a 2048 byte per settore): legge ISO 9660, Joliet, i nomi Rock Ridge (Linux) e **UDF** (immagini di Windows e DVD, dove l'albero ISO mostra solo un «README.TXT»).
- **Nuova immagine**, **Aggiungi file / cartella / contenuto di una cartella** (anche trascinandoli nella finestra), **Nuova cartella**, **Rinomina**, **Elimina**.
- **Salva** e **Salva con nome**: scrive ISO 9660 + Joliet, passando da un file temporaneo (un errore o «Ferma» non rovinano l'immagine aperta), poi rilegge il risultato.
- **Estrai selezione** e **Estrai tutto** con barra di avanzamento e pulsante Ferma; i nomi sono resi sicuri per Windows.
- **Avvio**: imposta un file come immagine di avvio BIOS o UEFI (El Torito, senza emulazione); le immagini avviabili già esistenti si leggono e si salvano di nuovo.
- **Capacità**: barra con CD 650/700 MB, DVD 4,7 GB, doppio strato, Blu-ray 25/50 GB; diventa rossa se si supera.
- Colonne ordinabili, selezione multipla (Ctrl, Maiusc), scorciatoie (Ctrl+N/O/S/A, F2, Canc, Backspace).

## Limiti dichiarati
- I file sopra i 4 GiB (come `install.wim`) si leggono e si estraggono; salvando si scrivono in più blocchi ISO 9660 (livello 3), ma non ho potuto provare che Windows Setup li accetti. Le immagini UDF si salvano come ISO 9660 + Joliet, non come UDF.
- Non masterizza dischi e non converte NRG/BIN-CUE/MDF.
- Le ISO «ibride» di Linux (avvio da chiavetta USB) perdono la parte ibrida quando si salvano: l'avvio da CD/DVD e da macchina virtuale resta.
- I collegamenti simbolici vengono saltati quando si aggiunge una cartella.

## Compilare
Su Windows con `AmbienteRust`: metti `costruisci-isodesk.cmd` accanto alle cartelle `rust`, `winlibs` e `git` e avvialo: crea `Progetti\IsoDesk\dist\IsoDesk-portable\IsoDesk.exe`.
Altrove: `cargo build --release`.

## Sicurezza e test
Niente `unwrap`/`expect`/`panic` nel codice. Ogni numero letto da un'immagine è trattato come ostile (limiti di profondità e di voci, cartelle che si richiamano, estensioni fuori dal file). I test includono andata e ritorno scrittura/lettura, checksum del catalogo di avvio, 400 immagini danneggiate a caso, cicli di cartelle e il tema senza bianco né grigio. Le immagini prodotte sono state lette con successo da un lettore ISO indipendente (pycdlib), sia con l'albero Joliet sia con quello ISO.
