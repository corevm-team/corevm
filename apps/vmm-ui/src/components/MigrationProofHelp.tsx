const proofHelp = {
  en: 'Migration rejected. The controller needs proof of a direct CoreSAN connection (UDS) and a verified receipt from the destination for each slot. Check the source binding and destination receipt for every disk and attached ISO.',
  de: 'Migration abgelehnt. Der Controller benötigt für jeden Steckplatz einen Nachweis der direkten CoreSAN-Verbindung (UDS) und eine geprüfte Empfangsbestätigung des Ziels. Prüfen Sie die Anbindung an der Quelle und den Zielbeleg für jeden Datenträger und jede eingebundene ISO.',
}

export default function MigrationProofHelp() {
  return navigator.language.startsWith('de') ? <span lang="de">{proofHelp.de}</span> : <span lang="en">{proofHelp.en}</span>
}
