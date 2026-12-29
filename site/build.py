from pathlib import Path
from base64 import b64encode
root=Path(__file__).parent
web=(root/'source.html').read_text().replace('__LICENSE__',(root/'LICENSE-font').read_text()+'\n'+(root/'LICENSE-icons').read_text()).replace('__FONT__',b64encode((root/'plex.woff2').read_bytes()).decode()).replace('<!--MOTION-->','<script>\n'+(root/'motion.js').read_text()+'\n</script>')
(root/'index.html').write_text(web)
