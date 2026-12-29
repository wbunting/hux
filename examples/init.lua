-- Example only: use model IDs from hux models --provider pi.
hux.agent {
  approval = 'ask',
  autotitle = {
    enabled = true,
    provider = 'pi', model = 'example/fast',
    fallbacks = {{ provider = 'pi', model = 'example/backup' }},
  },
}
