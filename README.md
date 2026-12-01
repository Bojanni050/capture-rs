# Capture

Houdt bij wat je op je pc doet — in Rust, lokaal, zonder cloud. Geïnspireerd op
[screenpipe](https://github.com/screenpipe/screenpipe), maar toegespitst op
Windows en met een ruisfilter dat serieus werk doet in plaats van alles te
bewaren.

Bij een wissel van voorgrondvenster reageert Capture direct (na een korte
debounce); daarnaast blijft er een periodieke controle als vangnet voor video,
canvas-apps en andere inhoud zonder Windows-events. Daarna leest het de tekst
uit, filtert ruis en slaat het resultaat doorzoekbaar op. Dat uitlezen gebeurt
via drie bronnen, in volgorde van betrouwbaarheid:

1. **UI Automation** — de tekens die de app zelf aan schermlezers geeft. Exact,
   geen leesfouten.
2. **OCR** — pixels lezen met de engine die in Windows zit. Werkt overal, maar
   raadt soms verkeerd, dus er gaat een kwaliteitsdrempel overheen.
3. **Beeld** — geeft geen van beide iets bruikbaars, dan bewaren we het frame
   zelf. Dat is de **image-fallback**, en die zorgt dat er nooit een gat in je
   tijdlijn valt.

## Wat het oplevert

```
$ capture search "kwartaalrapportage" --since 7d

12-08 14:22  outlook  [tekst]  RE: Kwartaalcijfers Q3 - Outlook
  ...de «kwartaalrapportage» moet uiterlijk vrijdag bij finance liggen...
  → http://127.0.0.1:7331/#8412

11-08 09:05  excel  [tekst]  Q3-2026.xlsx - Excel
  ...tabblad «kwartaalrapportage» bevat de definitieve marges...
  → http://127.0.0.1:7331/#8109
```

En op `http://127.0.0.1:7331` staat dezelfde zoekfunctie met een tijdlijn en de
bewaarde beelden erbij.

## Het ruisfilter

Dit is het verschil met "alles opslaan". Vier lagen, van goedkoop naar duur —
elke laag die iets afvangt, bespaart de laag erna:

| Laag | Vraag | Wat het afvangt |
|---|---|---|
| **1. Poort** | Mag dit venster überhaupt? | Idle (geen toets/muis), wachtwoordkluizen, incognito-vensters, uitgesloten apps/vensters/domeinen |
| **2. Beeld** | Is er iets veranderd? | Stilstaande schermen — een dHash-vergelijking vóór de dure OCR |
| **3. Tekst** | Wat hiervan is inhoud? | Terugkerende menubalken en statusbalken, per app afgeleerd |
| **4. Redactie** | Mag dit bewaard worden? | Creditcards, IBAN's, `password:`-regels, API-tokens |

Laag 3 is de interessantste. Het filter telt per app hoe vaak elke tekstregel
terugkomt. Wat in meer dan 60% van de frames van jouw editor staat, is de
menubalk — niet je werk. Die regels blijven wél in de bewaarde tekst staan
(zodat je een scherm compleet kunt terugkijken), maar gaan níét de zoekindex in.
Dat geheugen overleeft een herstart.

Wat het filter heeft weggegooid en waarom, zie je terug in `capture stats`.

## De accessibility-laag

Windows houdt voor schermlezers al een boom bij van wat er op je scherm staat:
knoppen, labels, tekstvelden, links. Die uitlezen geeft de **echte tekens** in
plaats van een gok op basis van pixels — geen `l` die een `1` wordt, geen
`socket` die `socker` wordt.

De valkuil is het aantal COM-aanroepen. Knoop-voor-knoop door de boom lopen kost
één cross-process call per property, en dan ben je trager dan OCR. Capture
haalt daarom de hele deelboom in **één** `FindAllBuildCache` op, met de
properties vooraf gedeclareerd, en leest daarna alleen nog uit de cache. De
wandeling gebruikt de *content view*, niet de raw view: dat laat elk decoratief
paneel en elke scrollbar links liggen.

**Wat je er in de praktijk van mag verwachten** (gemeten op een 2560×1440-scherm):

| App | knopen | tekens | tijd |
|---|---:|---:|---:|
| Notepad | 41 | 170 | 380 ms |
| Edge (leeg tabblad) | 38 | 110 | 240 ms |
| Explorer | 152 | 669 | 980 ms |
| Brave (artikelpagina) | 779 | 3166 | 1785 ms |
| Electron-app | 560 | 1572 | 2450 ms |
| PowerShell | 1 | 0 | 6 ms |

Ter vergelijking: OCR over datzelfde volledige scherm kost **290–510 ms** en
levert ~1700 tekens met kwaliteit 0.80. UIA is dus niet altijd sneller — voor
zware vensters is het juist trager. Wat het wél oplevert is exactheid, en op een
volle browserpagina ook méér tekst dan OCR eruit haalt.

Drie dingen om te weten:

- **Chromium-apps schakelen accessibility geleidelijk in.** De eerste keer dat
  je een Electron-app of browser bevraagt, krijg je nog niets; daarna loopt het
  binnen een paar metingen op (in de test: 184 → 645 → 1601 → 3166 tekens). De
  drempel `min_text_len` houdt die magere eerste oogst uit je archief.
- **Een UIA-aanroep kan hangen** als de doelapp vastzit. De lezer draait daarom
  op een eigen thread met een deadline; loopt die af, dan gaat OCR verder en
  slaat de volgende tik UIA over zolang de thread nog bezet is.
- **Niet elke app doet mee.** PowerShell en sommige Electron-apps geven een lege
  boom. Capture onthoudt dat per app en zet UIA daar tijdelijk uit, zodat je
  niet elke tik opnieuw voor niets wacht.
- **Sommige apps vriezen er zélf op.** Een gevirtualiseerde lijst als die van
  Everything (voidtools) bevat makkelijk miljoenen knopen, en die moet de app
  zelf op zijn UI-thread aanmaken voor de subtree-sweep — de app loopt dan vast,
  ook al houdt Captures eigen `timeout_ms` zich aan de deadline. Daarom staat
  `everything` standaard op de uia `app_denylist`: zo'n venster wordt gewoon
  via OCR gelezen en krijgt ook geen event-registratie.

`capture doctor` probeert UIA op al je open vensters en zegt per app of het
werkt — de snelste manier om te zien wat jouw mix oplevert.

## De image-fallback

Na OCR krijgt de tekst een kwaliteitsscore (0–1): hoeveel alfanumeriek, hoeveel
woorden zien er als échte woorden uit, hoeveel losse rommeltekens. Echte tekst
scoort ~0.8, OCR-ruis op een video of een spel scoort ~0.3.

- **Genoeg tekst en hoog genoeg scorend** → opgeslagen als tekst, doorzoekbaar.
- **Te weinig of te rommelig** → het frame zelf wordt als JPEG bewaard, met de
  reden erbij ("lage tekstkwaliteit (0.24 < 0.38)").

Die kwaliteitsdrempel geldt alleen voor OCR. UIA-tekst komt rechtstreeks uit de
app en bevat per definitie geen leesfouten, dus daar wordt alleen gekeken of er
ná het ruisfilter nog genoeg inhoud over is.

Zo valt er nooit een gat in je tijdlijn: je hebt óf de tekst, óf het beeld. Je
ziet de reden terug in de webinterface bij elk beeld-item.

## Wachtwoordvelden en de uitsluitingslijst

Twee signalen leren Capture wat het nooit mag vastleggen, zonder dat jij een
lijst met banken bijhoudt:

- **UIA `IsPassword`** — staat er ergens in de accessibility-boom van het
  venster een wachtwoordveld (ook buiten beeld gescrolld), dan wordt er niets
  van dat venster bewaard: geen tekst, geen OCR, geen beeld, en ook het lege
  segment met de venstertitel wordt weer weggegooid. Het **venster** (`app::titel`)
  komt op de uitsluitingslijst, niet de hele app: één instellingenscherm met een
  API-sleutelveld mag Word of je mailclient niet voorgoed stilleggen.
- **Browserextensie** — UIA ziet in een browser alleen een wachtwoordveld
  zolang het in beeld is, en weet niet welke site het is. De extensie in
  `browser-extension/` meldt de hostnaam van het actieve tabblad en of de
  DOM een `input[type=password]` heeft. Daarmee wordt het hele **domein**
  uitgesloten, dus ook de pagina's ná het inloggen. Zie
  [`browser-extension/README.md`](browser-extension/README.md) voor installeren.
  Zonder extensie werkt in browsers alleen de UIA-controle (per venstertitel).

Uitsluiten is **sticky**: wat er eenmaal op staat blijft staan tot jij het
weghaalt. Een dashboard dat na het inloggen geen wachtwoordveld meer toont mag
niet stilletjes weer meedoen.

```bash
capture exclude list
capture exclude add domain mijnbank.nl
capture exclude add app slack
capture exclude remove domain github.com   # bv. als het te grof bleek
```

Bij `monitor = "all"` geldt de wachtwoordveld-detectie via UIA alleen voor het
venster op het leidende scherm: de browserextensie rapporteert immers alleen het
actieve tabblad, en een wachtwoordveld in een venster op een ander scherm is per
definitie niet het actieve tabblad. Zet `uia.secondary = false` als je op de
bijvangst-schermen helemaal geen UIA wilt.

## Welke pixels, en van welk venster

Een screenshot van het hele scherm laat ook zien wat er ván een niet-
gemaximaliseerd venster nog zichtbaar is — een ander tabblad, een chatvenster
op de achtergrond, een sidebar. Zonder maatregel zou dat allemaal door OCR
gehaald en aan de verkeerde app toegeschreven worden.

Capture werkt daarom in twee lagen:

**Het leidende scherm** is het scherm waar het voorgrondvenster staat. Daar
snijdt Capture de screenshot bij tot de zichtbare rechthoek van dat ene venster
(`DwmGetWindowAttribute`/`DWMWA_EXTENDED_FRAME_BOUNDS`, met `GetWindowRect` als
terugval). Dat rechthoek wordt vlak vóór de screenshot opgevraagd, en er komt
een re-check ná de screenshot: wisselde het voorgrondvenster ondertussen, dan
wordt die tik overgeslagen in plaats van een verouderde rechthoek op de
verkeerde pixels toe te passen. Wat er op dat scherm om het venster heen staat
wordt niet gelezen.

**De overige schermen** zijn bijvangst, en daarvan wordt niets weggegooid: elk
zichtbaar venster wordt apart bijgesneden en gelezen, met zijn eigen app en
titel. Wat er in de z-order bovenop zo'n venster ligt (een dialoog, een
zwevend paneel, de taakbalk) wordt eerst wit gemaskeerd, zodat die pixels niet
aan het onderliggende venster worden toegeschreven. Vensters die zelf niets
meer laten zien — volledig bedekt, geminimaliseerd, DWM-cloaked, doorklikbaar
overlay (cursor, OSD) of een shell-venster zoals de taakbalk — worden
overgeslagen. Ook hier geldt de minimale oppervlakte-eis: een strookje van een
paar pixels levert geen capture op.

Elk venster houdt zijn eigen beeldhash, tekstgeheugen en segment, dus twee
vensters van dezelfde app (twee Explorer-vensters, twee terminals) beïnvloeden
elkaar niet en verschijnen als aparte segmenten in de tijdlijn.

**Privacy gaat vóór volledigheid**: wijst de poort (idle, denylist,
uitsluiting) het voorgrondvenster af, dan wordt de hele tik overgeslagen — ook
de bijvangst-schermen. Staat er een wachtwoordveld in het voorgrondvenster, dan
stopt de tik daar en worden de overige vensters niet meer verwerkt; op een
bijvangst-scherm sluit alleen dat ene venster zijn segment.

**UI Automation** leest de accessibility-boom die geworteld is in één specifiek
venster, dus content van een ander venster kan daar nooit in lekken. Het is
daarom de primaire bron op het leidende scherm én op de bijvangst-schermen; OCR
is de terugval, bijvoorbeeld wanneer UIA te weinig tekst teruggeeft of voor die
app tijdelijk is uitgeschakeld.

Dit vereist dat Capture per-monitor DPI-bewust is (`main.rs` zet dit bij het
opstarten) — zonder dat geeft Windows geschaalde coördinaten terug die niet
meer overeenkomen met de fysieke pixels van een screenshot, en zou het
bijsnijden het verkeerde stuk scherm pakken.

## Installatie

Nodig: Rust (stable, msvc-toolchain), Windows 10/11, en minstens één taalpakket
met OCR-ondersteuning (`capture doctor` vertelt je of dat er is).

```bash
cargo build --release
```

De binary staat in `target/release/capture.exe`.

Wil je er een installeerbare versie van maken (per gebruiker, geen admin, met
startmenu-snelkoppelingen en een autostart-vinkje):

```powershell
choco install innosetup -y     # eenmalig
.\installer\build.ps1
```

Dat levert `dist\Capture-<versie>-setup.exe` op; zie
[`installer/README.md`](installer/README.md) voor wat de installer wel en niet
doet.

## Gebruik

```bash
capture                     # start de opname (zelfde als `capture start`)
capture doctor              # controleer uia per app, OCR, schermen, database
capture start               # opnemen + webinterface + tray-icoon, helemaal los van de console
capture start --show-console --no-tray  # klassiek: alles in de terminal
capture start --tray --hide-console  # hetzelfde als kaal `start` (legacy-vlaggen)
capture start --no-server   # alleen opnemen
capture serve               # alleen de webinterface

capture search "factuur" --since 30d --app outlook
capture search "" --since 2h --kind image   # wat is er beeld geworden?
capture stats --since 7d
capture purge --older-than 60d --yes
capture config --init       # schrijf alle instellingen naar een bestand

capture autostart enable    # start automatisch op bij het inloggen (met tray-icoon)
capture autostart disable
capture autostart status
```

## Systemtray-icoon en automatisch opstarten

`capture start` toont standaard een stip in de systemtray die de status van de
opname laat zien (uit te zetten met `--no-tray`):

| Kleur | Betekent |
|---|---|
| 🟢 groen | opname actief |
| 🟡 geel | je bent even weg (idle) |
| 🔴 rood | de laatste tik mislukte |

Rechtsklik erop voor het dashboard, een vinkje voor automatisch opstarten en
"Capture afsluiten". Dubbelklikken opent meteen het dashboard.

Voor automatisch opstarten bij het inloggen, zonder het icoon zelf elke keer
aan te hoeven zetten:

```bash
capture autostart enable
```

Dit zet `capture.exe start --tray --hide-console` in de `Run`-sleutel van je eigen
Windows-account (`HKCU\...\Run`) — geen adminrechten nodig, en het start pas
ná inloggen (dus met je bureaublad en schermen al actief). `capture
autostart disable` zet het weer uit; `capture autostart status` laat zien
wat er nu staat.

`doctor` probeert UIA op al je open vensters én doet een echte OCR-proefopname,
met tijden erbij — de snelste manier om je drempels te ijken.

## Logbestand

Elke start schrijft naar `%LOCALAPPDATA%\Capture\logs\capture.log`, ook
wanneer er geen terminal is (autostart, `--hide-console`). Elke regel gaat
direct naar schijf, dus ook na een harde crash staat de laatste regel er nog:

```bash
grep STARTUP "$LOCALAPPDATA/Capture/logs/capture.log"   # fasen van elke start
```

De `STARTUP`-regels markeren de fasen (config, lock, database, server,
embeddings, pipeline) met een `+N ms`-tijd sinds het begin. Een sessie zonder
`einde`-regel is niet netjes gestopt; panics staan er als `PANIEK`. Het
bestand groeit tot 5 MB en schuift dan bij de volgende start op naar
`capture.1.log`. `capture doctor` toont het pad en de grootte.

## Configuratie

`capture config --init` schrijft alle defaults naar
`%LOCALAPPDATA%\Capture\capture.toml`. De knoppen die er het meest
toe doen:

```toml
[capture]
interval_secs = 4.0        # tempo terwijl je werkt
idle_interval_secs = 60.0  # tempo terwijl je weg bent
idle_after_secs = 90       # wanneer je als "weg" telt
monitor = "primary"        # of "all", of een index

[uia]
enabled = true               # accessibility-boom als primaire bron
min_text_len = 120           # minder tekens dan dit -> doorschuiven naar OCR
timeout_ms = 2500            # daarna gaat OCR verder; de boom mag doorwerken
failures_before_skip = 3     # daarna gaat uia voor die app tijdelijk uit
retry_after_secs = 600       # en krijgt hij daarna weer een kans
app_denylist = ["everything"] # apps waarvoor je uia nooit wilt proberen
secondary = true             # ook vensters op bijvangst-schermen via uia lezen

[ocr]
min_text_len = 24          # minder tekens dan dit → beeld-fallback
min_quality = 0.38         # lagere score dan dit → beeld-fallback

[filter]
phash_threshold = 4        # hoger = meer frames gelden als "onveranderd"
boilerplate_ratio = 0.6    # regel in >60% van de frames = vaste UI
app_denylist = ["bitwarden", "keepass", "1password", ...]  # kale naam of met .exe; paden worden ook gesnapt
redact = true

[browser]
enabled = true             # bridge voor de browserextensie
port = 8765                # zie browser-extension/README.md
max_age_secs = 15.0        # oudere meldingen vertrouwen we niet

[ship]
enabled = false            # true = gefilterde tekst naar Foundation sturen
endpoint = "http://100.65.0.15:4577/api/ingest/capture"
interval_secs = 300.0      # token: env CAPTURE_INGEST_TOKEN of auth_token = "..."

[storage]
keep_frames = "fallback"   # "always" | "fallback" | "never"
retention_days = 45        # alles ouder dan dit verdwijnt
frame_retention_days = 10  # afbeeldingen eerder, tekst blijft langer
```

Bij `monitor = "all"` behandelt Capture elk scherm als een eigen bron. Het scherm
waar het voorgrondvenster staat is leidend: daarvan wordt alleen dat venster
gelezen, met UIA. Op de andere schermen krijgt elk zichtbaar venster een eigen
bijsnijding, een eigen beeldhash en tekstvergelijking, en een eigen segment. Zo
kan tekst op één scherm een tweede scherm niet wegfilteren, en komt tekst ook
niet bij de verkeerde app terecht.

Retentie draait automatisch elk uur terwijl `start` loopt.

## API

De webserver bindt op 127.0.0.1 en heeft **geen authenticatie** — de aanname is
dat dit alleen op je eigen machine bereikbaar is. Zet je `bind` breder open, doe
dat dan achter een proxy die de toegang regelt.

| Endpoint | Wat het geeft |
|---|---|
| `GET /api/search?q=&app=&kind=&from=&to=&limit=` | Zoekresultaten met fragment |
| `GET /api/timeline?from=&to=` | Vensters in een tijdvak, met duur |
| `GET /api/stats?from=&to=` | Aantallen, top-apps, wat het filter afving |
| `GET /api/capture/{id}` | Eén capture, volledige tekst en de bron (`uia`/`ocr`) |
| `GET /api/frame/{id}` | De bewaarde afbeelding (JPEG) |
| `GET /api/apps` | Alle apps die zijn gezien |
| `GET /api/status` | Processtatus (wat anders in de terminal staat) |
| `GET /api/logs` | De laatste logregels uit het geheugen |

Bruikbaar om een LLM je eigen geschiedenis te laten bevragen:

```bash
curl "http://127.0.0.1:7331/api/search?q=deployment&from=$(date -d '2 days ago' +%s)"
```

## Waar staat wat

```
src/
  capture/    screenshot (xcap), actief venster (Win32), idle-detectie
  uia/        UI Automation: de accessibility-boom, met timeout en per-app geheugen
  ocr/        Windows.Media.Ocr op een eigen thread
  filter/     de vier lagen: dedupe, text, privacy, en mod.rs die ze aanstuurt
  store/      SQLite + FTS5, en frames als JPEG op schijf
  embeddings/ semantische laag (experimenteel, uit by default — zie hieronder)
  server/     axum: JSON-API en de ingebouwde webpagina
  browser.rs  bridge naar de browserextensie (alleen extensies, alleen 127.0.0.1)
  ship.rs     optionele shipper naar Foundation, met cursor in SQLite
  ship_state.rs onthoudt dat de shipper aan stond (overleeft een upgrade)
  pipeline.rs de opnamelus die alles aan elkaar knoopt
browser-extension/  MV3-extensie: domein + wachtwoordveld van het actieve tabblad
```

## Foundation (optioneel)

Standaard blijft alles op deze machine. Wil je dat captures ook buiten deze
machine beschikbaar komen, zet dan `[ship] enabled = true`. Capture stuurt dan
elke 5 minuten de nieuwe `index_text` (dus zonder terugkerende menubalken en
zonder gevoelige patronen) als één JSON-object per capture naar de
**Ingestie Gateway van Foundation** — `POST /api/ingest/capture`, zie
[Bojanni050/Foundation](https://github.com/Bojanni050/Foundation), het geheugen
met één API. Foundation schrijft alles binnen als `observation`; het
ruisfilteren gebeurt hier, aan de capture-kant. Het exacte veldcontract staat
in [`docs/foundation-gateway.md`](docs/foundation-gateway.md).

- De **eerste keer** begint de shipper bij de nieuwste capture, niet bij de
  hele historie.
- **Hervatten na een upgrade**: Capture onthoudt endpoint, interval en de
  (met Windows DPAPI versleutelde) token in `data/ship_state.json`, naast de
  database. Ontbreekt de `[ship]`-sectie daarna — bijvoorbeeld omdat een
  herinstallatie `capture.toml` niet meenam — dan hervat de shipper met die
  stand, logt hij dat, en loopt de achterstand mee in de eerstvolgende ronde.
  Staat `[ship]` er wél met `enabled = false`, dan is dat een bewuste keuze en
  blijft hij uit.
- `/api/status` toont naast `ship_enabled` ook `ship_origin` (`config`,
  `state` of `off`) en `ship_backlog`: het aantal captures dat nog op
  Foundation wacht. `capture doctor` waarschuwt als die wachtrij groeit
  terwijl de shipper uit staat.
- Een cursor in SQLite schuift pas op nadat Foundation de POST met 2xx
  bevestigde; bij een storing gaat dezelfde batch de volgende ronde opnieuw.
- Dedup op de capture-url (`capture://capture/<id>`): Foundation updatet een
  bestaande rij in plaats van hem te verdubbelen.
- Endpoint staat standaard op `http://100.65.0.15:4577/api/ingest/capture`
  (Tailscale, geen TLS). Het token komt uit `CAPTURE_INGEST_TOKEN` of
  `ship.auth_token` en staat op de VPS in `server/data/token.txt`.
- Foundation is streng: onbekende of verboden velden leveren een 422 op
  (`status` en `providerConversationId` zijn server-eigendom). Daarom stuurt
  de shipper alleen de toegestane velden.

## Semantisch zoeken (experimenteel)

Naast FTS5 zit er een `[embeddings]`-sectie in de config (`enabled = false`
standaard) die captures groepeert, embedt en in pgvector opslaat voor
`capture search --semantic`. Met `provider = "fastembed"` gebruikt dat een
echt lokaal model (`intfloat/multilingual-e5-small`, ONNX Runtime, CPU,
NL+EN) — geen cloud-aanroep, wel een eenmalige download van ~118 MB bij een
lege modelcache. De default blijft `provider = "mock"`, dus `enabled = true`
alleen triggert nooit ongevraagd die download.

Dit is nog geen afgeronde feature: zonder een draaiende Postgres/pgvector
deelt geen enkele losse CLI-aanroep (`capture search --semantic`,
`capture embeddings status/rebuild`) zijn data met een lopend
`capture start`-proces — alleen de ingebouwde webinterface van dat proces
zelf ziet wat er geïndexeerd is. Zie
[`docs/embeddings-proposal.md`](docs/embeddings-proposal.md) voor de
volledige architectuur en een expliciete lijst bekende beperkingen voordat je
het aanzet.

## Privacy

Standaard blijft alles lokaal: SQLite en JPEG's onder
`%LOCALAPPDATA%\Capture\data`. Er gaat niets naar buiten en er zit geen
telemetrie in. De enige uitzondering is de shipper (`[ship] enabled = true`),
die uit staat tot jij hem aanzet en dan alleen gefilterde tekst naar Foundation
stuurt. Het logbestand (`%LOCALAPPDATA%\Capture\logs`) bevat app-namen, paden
en foutmeldingen — geen scherminhoud.

Wat je zelf moet weten: dit legt vast wat er op je scherm staat. De denylist en
de redactie vangen de voor de hand liggende gevallen af, maar niet alles.
Controleer `app_denylist` voordat je dit langere tijd laat draaien, en gebruik
`capture purge` als je iets kwijt wilt.
