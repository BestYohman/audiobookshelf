<template>
  <modals-modal v-model="show" name="book-replacement" :processing="processing" :width="700" height="unset">
    <template #outer>
      <div class="absolute top-0 left-0 p-5 w-2/3 overflow-hidden">
        <h1 class="text-3xl text-white truncate">{{ $strings.HeaderFindReplacement }}</h1>
      </div>
    </template>

    <div class="w-full rounded-lg bg-bg box-shadow-md overflow-y-auto overflow-x-hidden p-4 sm:p-6" style="max-height: 80vh">
      <p class="text-base pb-4">{{ $getString('MessageFindReplacementDescription', [title]) }}</p>

      <form class="flex items-end pb-4" role="search" @submit.prevent="search">
        <div class="grow mr-2">
          <label for="replacement-search" class="px-1 text-sm font-semibold">{{ $strings.LabelSearchReplacement }}</label>
          <ui-text-input v-model="query" input-id="replacement-search" class="w-full text-sm" />
        </div>
        <ui-btn type="submit" small class="h-10">{{ $strings.ButtonSearch }}</ui-btn>
      </form>

      <p role="status" class="text-sm text-gray-300 pb-2">{{ statusText }}</p>

      <ul v-if="replacements.length" class="divide-y divide-white/10">
        <li v-for="replacement in replacements" :key="replacement.libraryItemId" class="flex items-center py-3">
          <div class="grow min-w-0 pr-4">
            <p class="text-base">{{ replacement.title }}</p>
            <p v-if="replacement.subtitle" class="text-sm text-gray-300">{{ replacement.subtitle }}</p>
            <p class="text-sm text-gray-300">{{ detailsOf(replacement) }}</p>
            <p class="text-xs text-gray-400 break-words">{{ replacement.path }}</p>
          </div>
          <ui-btn color="bg-success" small :aria-label="$getString('LabelUseReplacement', [replacement.title, replacement.path])" @click="choose(replacement)">{{ $strings.ButtonUseThisCopy }}</ui-btn>
        </li>
      </ul>
    </div>
  </modals-modal>
</template>

<script>
export default {
  props: {
    value: Boolean,
    libraryItem: {
      type: Object,
      default: () => {}
    }
  },
  data() {
    return {
      processing: false,
      query: '',
      replacements: [],
      statusText: ''
    }
  },
  watch: {
    show(newVal) {
      if (!newVal) return
      this.query = ''
      this.load()
    }
  },
  computed: {
    show: {
      get() {
        return this.value
      },
      set(val) {
        this.$emit('input', val)
      }
    },
    title() {
      return this.libraryItem?.media?.metadata?.title || ''
    }
  },
  methods: {
    detailsOf(replacement) {
      const details = [replacement.authors.join(', ')]
      if (replacement.narrators.length) details.push(this.$getString('LabelNarratedBy', [replacement.narrators.join(', ')]))
      details.push(this.$elapsedPretty(replacement.duration))
      return details.filter(Boolean).join(' · ')
    },
    search() {
      this.load()
    },
    async load() {
      this.processing = true
      this.statusText = this.$strings.MessageLoading
      const query = this.query.trim()
      try {
        const data = await this.$axios.$get(`/api/items/${this.libraryItem.id}/replacements`, { params: query ? { q: query } : {} })
        this.replacements = data.replacements
        if (this.replacements.length) {
          this.statusText = this.$getString(query ? 'MessageReplacementsFound' : 'MessageReplacementsSuggested', [this.replacements.length])
        } else {
          this.statusText = query ? this.$getString('MessageNoSearchResultsFor', [query]) : this.$strings.MessageNoReplacementsSuggested
        }
      } catch (error) {
        console.error('Failed to load replacements', error)
        this.replacements = []
        this.statusText = this.$strings.ToastFailedToLoadData
      }
      this.processing = false
    },
    async choose(replacement) {
      this.processing = true
      try {
        await this.$axios.$post(`/api/items/${this.libraryItem.id}/replacement`, { libraryItemId: replacement.libraryItemId })
        this.$toast.success(this.$strings.ToastReplacementSuccess)
        // Updates the number of issues in the side bar
        this.$store.dispatch('libraries/fetch', this.libraryItem.libraryId)
        this.show = false
      } catch (error) {
        console.error('Failed to replace book', error)
        this.$toast.error(error.response?.data || this.$strings.ToastReplacementFailed)
      }
      this.processing = false
    }
  }
}
</script>
